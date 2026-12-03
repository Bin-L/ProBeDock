use crate::discover::UsbProbeDiagnostic;
use crate::elf::ResolvedLocation;
use crate::jlink::{
    BreakpointInfo, FlashParams, FlashResult, HaltWaitResult, JLinkConnectParams, JLinkEvent,
    JLinkProbeInfo, JLinkStatus, TargetDiagnosis,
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
    use crate::jlink::{compute_file_sha256, decode_rtt_mode, normalize_reset_mode, RttChannelInfo};
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use probe_rs::config::Registry;
    use probe_rs::flashing::{
        download_file_with_options, BinLoader, BinOptions, DownloadOptions, ElfLoader, ElfOptions,
        HexLoader,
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
            mode: String,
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
            addr: u32,
            reply: Sender<Result<(), String>>,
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
        last_flash_sha256: Option<String>,
        last_flash_device: Option<String>,
    }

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

        pub fn reset(&self, mode: &str) -> Result<(), String> {
            let m = normalize_reset_mode(Some(mode))?;
            self.rpc(|reply| Cmd::Reset { mode: m, reply })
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

        pub fn clear_breakpoint(&self, addr: u32) -> Result<(), String> {
            self.rpc(|reply| Cmd::ClearBreakpoint { addr, reply })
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

        let cands = probe_rs_device_candidates(&params.device);
        let registry = Registry::from_builtin_families();
        let mut last_err = None;
        for cand in &cands {
            // Check target in builtin registry first so we don't consume `probe` on mismatch.
            if registry.get_target_by_name(cand).is_ok() {
                let session = probe
                    .attach(cand.as_str(), Permissions::default())
                    .map_err(|e| format!("probe-rs 连接芯片 `{cand}` 失败: {e}"))?;
                return Ok(ActiveSession {
                    session,
                    device: cand.clone(),
                    interface: proto.to_string(),
                    speed_khz: speed,
                    serial_str,
                    rtt_block_addr: params.rtt_address,
                    rtt: None,
                    rtt_scan_attempts: 0,
                    last_rtt_attempt: Instant::now() - Duration::from_secs(10),
                    breakpoints: Vec::new(),
                    last_flash_sha256: None,
                    last_flash_device: None,
                });
            }
            last_err = Some(cand.clone());
        }

        // Fall back to direct attach with original name (covers fuzzy probe-rs matching).
        let target = last_err.unwrap_or_else(|| params.device.clone());
        let session = probe
            .attach(target.as_str(), Permissions::default())
            .map_err(|e| format!("probe-rs 连接芯片 `{target}` 失败: {e}"))?;

        Ok(ActiveSession {
            session,
            device: target,
            interface: proto.to_string(),
            speed_khz: speed,
            serial_str,
            rtt_block_addr: params.rtt_address,
            rtt: None,
            rtt_scan_attempts: 0,
            last_rtt_attempt: Instant::now() - Duration::from_secs(10),
            breakpoints: Vec::new(),
            last_flash_sha256: None,
            last_flash_device: None,
        })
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
            _ => {
                let mut buf = vec![0u8; clamped];
                core.read_8(addr as u64, &mut buf)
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
            _ => {
                core.write_8(addr as u64, data)
                    .map_err(|e| format!("写入内存 0x{addr:08X} 失败: {e}"))?;
                Ok(data.len())
            }
        }
    }

    fn actor_loop(
        rx: Receiver<Cmd>,
        events: Sender<JLinkEvent>,
        status: Arc<Mutex<JLinkStatus>>,
        sym: Arc<Mutex<Option<ElfSymbolizer>>>,
    ) {
        let mut active: Option<ActiveSession> = None;
        let mut up_channels: Vec<RttChannelInfo> = Vec::new();
        let mut down_channels: Vec<RttChannelInfo> = Vec::new();
        let mut pending_halts: Vec<PendingHaltWait> = Vec::new();
        let mut read_buf = [0u8; 4096];

        loop {
            while let Ok(cmd) = rx.try_recv() {
                match cmd {
                    Cmd::Shutdown => return,
                    Cmd::Disconnect { reply } => {
                        active = None;
                        up_channels.clear();
                        down_channels.clear();
                        sync_status(&status, None, &up_channels, &down_channels, None);
                        let _ = events.send(JLinkEvent::Sys {
                            text: "probe-rs 已断开连接".to_owned(),
                        });
                        let _ = reply.send(Ok(()));
                    }
                    Cmd::Connect {
                        params,
                        selector,
                        reply,
                    } => {
                        active = None;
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
                        let started = Instant::now();
                        let sha = compute_file_sha256(&params.firmware_path).ok();
                        let prev_sha = active.as_ref().and_then(|a| a.last_flash_sha256.clone());
                        let same_dev = active.as_ref().is_some_and(|a| {
                            a.last_flash_device.as_deref() == Some(params.connect.device.as_str())
                        });

                        if !params.force && sha.is_some() && sha == prev_sha && same_dev {
                            let rtt_addr = params
                                .explicit_rtt_addr
                                .or_else(|| {
                                    resolve_rtt_address(
                                        params.elf_path.as_deref(),
                                        params.map_path.as_deref(),
                                    )
                                })
                                .map(|a| format!("0x{a:08X}"));
                            if let Some(a) = active.as_mut() {
                                if let Ok(mut core) = a.session.core(0) {
                                    let _ = core.reset();
                                }
                                a.rtt = None;
                                a.rtt_scan_attempts = 0;
                                let (up, down) = try_attach_rtt(a, &events);
                                up_channels = up.clone();
                                down_channels = down.clone();
                                sync_status(&status, Some(a), &up_channels, &down_channels, None);
                            }
                            let _ = events.send(JLinkEvent::Epoch {
                                text: format!(
                                    "跳过相同固件烧录（SHA-256 未变化），已复位重启 ({})",
                                    params.firmware_path.display()
                                ),
                            });
                            let _ = reply.send(Ok(FlashResult {
                                firmware_path: params.firmware_path.display().to_string(),
                                elf_path: params.elf_path.map(|p| p.display().to_string()),
                                rtt_address: rtt_addr,
                                bytes_written: 0,
                                skipped_identical: true,
                                sha256: sha,
                                rtt_attached: active.as_ref().is_some_and(|a| a.rtt.is_some()),
                                up_channels: up_channels.clone(),
                                down_channels: down_channels.clone(),
                                duration_ms: started.elapsed().as_millis() as u64,
                            }));
                            continue;
                        }

                        let mut target_rtt = params.explicit_rtt_addr.or_else(|| {
                            resolve_rtt_address(
                                params.elf_path.as_deref(),
                                params.map_path.as_deref(),
                            )
                        });
                        if let Some(r) = target_rtt {
                            let _ = &r;
                        }
                        if active.is_none() {
                            match connect_session(&params.connect, selector.as_deref()) {
                                Ok(sess) => active = Some(sess),
                                Err(e) => {
                                    sync_status(&status, None, &[], &[], Some(&e));
                                    let _ = reply.send(Err(e));
                                    continue;
                                }
                            }
                        }

                        let a = active.as_mut().unwrap();
                        a.rtt = None;
                        let ext = params
                            .firmware_path
                            .extension()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        let mut opts = DownloadOptions::default();
                        opts.verify = true;

                        let dl_res = if ext == "hex" || ext == "ihex" {
                            download_file_with_options(
                                &mut a.session,
                                &params.firmware_path,
                                HexLoader,
                                opts,
                            )
                        } else if ext == "bin" {
                            download_file_with_options(
                                &mut a.session,
                                &params.firmware_path,
                                BinLoader(BinOptions {
                                    base_address: Some(params.base_addr as u64),
                                    skip: 0,
                                }),
                                opts,
                            )
                        } else {
                            download_file_with_options(
                                &mut a.session,
                                &params.firmware_path,
                                ElfLoader(ElfOptions::default()),
                                opts,
                            )
                        };

                        match dl_res {
                            Ok(()) => {
                                if let Ok(mut core) = a.session.core(0) {
                                    let _ = core.reset();
                                }
                                a.rtt_block_addr = target_rtt.or(params.connect.rtt_address);
                                a.rtt_scan_attempts = 0;
                                a.last_flash_sha256 = sha.clone();
                                a.last_flash_device = Some(params.connect.device.clone());
                                let _ = events.send(JLinkEvent::Epoch {
                                    text: format!(
                                        "probe-rs 烧录完成 ({}) · {}ms",
                                        params.firmware_path.display(),
                                        started.elapsed().as_millis()
                                    ),
                                });
                                let (up, down) = try_attach_rtt(a, &events);
                                up_channels = up.clone();
                                down_channels = down.clone();
                                sync_status(&status, Some(a), &up_channels, &down_channels, None);
                                let _ = reply.send(Ok(FlashResult {
                                    firmware_path: params.firmware_path.display().to_string(),
                                    elf_path: params.elf_path.map(|p| p.display().to_string()),
                                    rtt_address: target_rtt.take().map(|v| format!("0x{v:08X}")),
                                    bytes_written: 1,
                                    skipped_identical: false,
                                    sha256: sha,
                                    rtt_attached: a.rtt.is_some(),
                                    up_channels: up,
                                    down_channels: down,
                                    duration_ms: started.elapsed().as_millis() as u64,
                                }));
                            }
                            Err(e) => {
                                let msg = format!("probe-rs 烧录失败: {e}");
                                sync_status(&status, Some(a), &up_channels, &down_channels, Some(&msg));
                                let _ = reply.send(Err(msg));
                            }
                        }
                    }
                    Cmd::Reset { mode, reply } => {
                        let Some(a) = active.as_mut() else {
                            let _ = reply.send(Err("probe-rs 未连接".to_owned()));
                            continue;
                        };
                        let res = a
                            .session
                            .core(0)
                            .and_then(|mut c| c.reset())
                            .map_err(|e| format!("probe-rs 复位失败: {e}"));
                        if res.is_ok() {
                            a.rtt = None;
                            a.rtt_scan_attempts = 0;
                            let _ = events.send(JLinkEvent::Epoch {
                                text: format!("目标芯片已复位 (probe-rs {mode})"),
                            });
                            let (up, down) = try_attach_rtt(a, &events);
                            up_channels = up;
                            down_channels = down;
                            sync_status(&status, Some(a), &up_channels, &down_channels, None);
                        }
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
                            deadline: Instant::now() + Duration::from_millis(timeout_ms.clamp(50, 30_000)),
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
                    Cmd::ClearBreakpoint { addr, reply } => {
                        let res = match active.as_mut() {
                            Some(a) => match a.session.core(0) {
                                Ok(mut core) => {
                                    let clean = addr & !1;
                                    let r = core
                                        .clear_hw_breakpoint(clean as u64)
                                        .map_err(|e| format!("清除断点失败: {e}"));
                                    a.breakpoints.retain(|b| b.addr_u32 != clean);
                                    r
                                }
                                Err(e) => Err(format!("获取核心句柄失败: {e}")),
                            },
                            None => Err("probe-rs 未连接".to_owned()),
                        };
                        let _ = reply.send(res);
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
                        let res = match active.as_mut() {
                            Some(a) => {
                                let dev = a.device.clone();
                                match a.session.core(0) {
                                    Ok(mut c) => {
                                        let arch = format!("{:?}", c.architecture());
                                        let was_halted = c.core_halted().unwrap_or(false);
                                        let mut auto_halted = false;
                                        if !was_halted {
                                            if c.halt(Duration::from_millis(200)).is_ok() {
                                                auto_halted = true;
                                            }
                                        }
                                        let mut registers = BTreeMap::new();
                                        let regs_def = c.registers();
                                        for r in regs_def.core_registers() {
                                            if let Ok(v) = c.read_core_reg::<u64>(r.id()) {
                                                registers.insert(r.name().to_owned(), format!("0x{:08X}", v as u32));
                                            }
                                        }
                                        let pc_val = read_core_pc_u32(&mut c).ok();
                                        let lr_val: Option<u32> = c
                                            .read_core_reg::<u64>(c.return_address().id())
                                            .ok()
                                            .map(|v| v as u32);
                                        let mut fault_registers = BTreeMap::new();
                                        let mut fault_hints = Vec::new();
                                        let mut has_fault = false;

                                        if arch.contains("Arm") {
                                            if let Ok(icsr) = c.read_word_32(0xE000_ED04) {
                                                fault_registers.insert("ICSR".into(), format!("0x{icsr:08X}"));
                                            }
                                            if let Ok(cfsr) = c.read_word_32(0xE000_ED28) {
                                                fault_registers.insert("CFSR".into(), format!("0x{cfsr:08X}"));
                                                if cfsr != 0 {
                                                    has_fault = true;
                                                    fault_hints.push(format!("CFSR=0x{cfsr:08X} 非零"));
                                                }
                                            }
                                            if let Ok(hfsr) = c.read_word_32(0xE000_ED2C) {
                                                fault_registers.insert("HFSR".into(), format!("0x{hfsr:08X}"));
                                                if hfsr & (1 << 30) != 0 {
                                                    has_fault = true;
                                                    fault_hints.push("HFSR.FORCED: HardFault 上升级异常".into());
                                                }
                                            }
                                            if dev.to_ascii_uppercase().starts_with("STM32F4") {
                                                if let Ok(csr) = c.read_word_32(0x4002_3874) {
                                                    fault_registers.insert("RCC_CSR".into(), format!("0x{csr:08X}"));
                                                }
                                            }
                                        }
                                        let kept_halted = auto_halted && has_fault;
                                        if auto_halted && !kept_halted {
                                            let _ = c.run();
                                        }
                                        Ok(TargetDiagnosis {
                                            halted: was_halted || kept_halted,
                                            auto_halted_for_sample: auto_halted,
                                            kept_halted_on_fault: kept_halted,
                                            arch_family: arch,
                                            active_exception: None,
                                            reset_reason: None,
                                            registers,
                                            fault_registers,
                                            fault_hints,
                                            pc_location: pc_val.and_then(|v| resolve_loc(&sym, v)),
                                            lr_location: lr_val.and_then(|v| resolve_loc(&sym, v)),
                                            exception_frame: None,
                                            exception_pc_location: None,
                                            exception_lr_location: None,
                                            stack_backtrace: Vec::new(),
                                        })
                                    }
                                    Err(e) => Err(format!("获取核心失败: {e}")),
                                }
                            }
                            None => Err("probe-rs 未连接".to_owned()),
                        };
                        let _ = reply.send(res);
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
                if a.rtt.is_none()
                    && a.rtt_scan_attempts < 5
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
        pub fn reset(&self, _m: &str) -> Result<(), String> {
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
        pub fn clear_breakpoint(&self, _addr: u32) -> Result<(), String> {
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
