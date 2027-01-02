pub mod build;
pub mod capability;
pub mod chip;
pub mod config;
pub mod discover;
pub mod elf;
pub mod esp_debug;
pub mod espidf;
pub mod firmware;
mod http_auth;
pub mod input;
pub mod jlink;
pub mod keil;
pub mod mcp;
pub mod probe;
pub mod progress;
pub mod protection;
pub mod svd;
pub mod update;

use build::{
    build_project, detect_project_kind, inspect_project, shell_command,
    BuildRequest as MultiBuildRequest,
};
use config::{
    default_config_path, default_recordings_dir, load_config, same_name, save_config, AppConfig, LastBuild,
};
use discover::{discover_environment, list_serial_ports, list_usb_probes, EnvironmentSummary};
use elf::{
    compute_footprint, find_symbol, inspect_elf, list_symbols, resolve_rtt_address,
    ElfSymbolizer, MemoryFootprint,
};
use input::{
    format_raw_hex_lines, strip_ansi, validate_com_name, LineFramer, StreamEvent,
    TelnetRttManager, UartConfig, UartManager, IDLE_FLUSH_MS,
};
use jlink::{
    FlashParams, JLinkConnectParams, JLinkEvent, JLinkManager, JLinkStatus,
};
use keil::inspect_uvprojx;
use probe::{
    choose_probe_backend, list_probe_rs_probes, merge_probe_lists, ProbeListEntry, ProbeRsManager,
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use svd::{bulk_read_hazard, decode_register_value, discover_svd_file, SvdIndex};

pub const PORT: u16 = 37651;
const RETAIN: usize = 4000;
const DEFAULT_BATCH: usize = 256;
const MAX_BATCH: usize = 1000;
/// 每隔多少行记录一次磁盘偏移，翻页时直接 seek，避免从头扫描整个 JSONL。
const DISK_INDEX_STRIDE: u64 = 256;
const RESET_LOOP_WINDOW_MS: u64 = 60_000;
/// 首次启动之外，窗口期内再自行重启这么多次即判定为重启循环（合计 4 次启动）。
const RESET_LOOP_THRESHOLD: usize = 3;
const SVD_BULK_LIMIT: usize = 48;
const NO_AUTO_HALT_NOTE: &str =
    "已开启实时目标保护，未自动暂停 CPU 抓取现场；确认安全后可显式调用 diagnose_target";
const EPOCH_SETTLE: Duration = Duration::from_millis(500);
const RECORDINGS_HINT_BYTES: u64 = 2 << 30;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn parse_hex_addr(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u32::from_str_radix(hex, 16).map_err(|_| format!("无效的十六进制地址：{raw}"))
    } else {
        trimmed
            .parse::<u32>()
            .map_err(|_| format!("无效的地址格式：{raw}"))
    }
}

pub fn parse_hex_bytes(raw: &str) -> Result<Vec<u8>, String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ',' && *c != ';')
        .collect();
    let cleaned = cleaned.replace("0x", "").replace("0X", "");
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    if cleaned.len() % 2 != 0 {
        return Err("HEX 字节串长度必须为偶数".into());
    }
    let mut out = Vec::with_capacity(cleaned.len() / 2);
    for i in (0..cleaned.len()).step_by(2) {
        let byte = u8::from_str_radix(&cleaned[i..i + 2], 16)
            .map_err(|_| format!("无效的 HEX 字节：{}", &cleaned[i..i + 2]))?;
        out.push(byte);
    }
    Ok(out)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Row {
    pub id: u64,
    pub ts: u64,
    #[serde(default = "default_epoch")]
    pub epoch: u64,
    pub source: String,
    /// 多设备时，这一行来自哪个设备。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_name: Option<String>,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
}

fn default_epoch() -> u64 {
    1
}

#[derive(Clone, Debug, Default)]
pub struct LogQuery {
    pub after: u64,
    pub session: Option<String>,
    pub limit: usize,
    pub tail: Option<usize>,
    pub epoch: Option<u64>,
    pub source: Option<String>,
    pub device: Option<String>,
    pub channel: Option<u32>,
    pub contains: Option<String>,
    pub include_raw: bool,
    pub compact: bool,
}

/// 硬件链路。同一时间各有一条，可以分属不同设备（如 STM32 走探针、ESP32 走串口）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Link {
    Probe,
    Uart,
}

impl Link {
    fn label(self) -> &'static str {
        match self {
            Self::Probe => "调试探针",
            Self::Uart => "串口",
        }
    }

    fn of_source(source: &str) -> Option<Self> {
        match source {
            "RTT" | "SWO" => Some(Self::Probe),
            "UART" => Some(Self::Uart),
            _ => None,
        }
    }
}

/// 日志筛选范围：来源与设备。只按来源筛选时可直接传 `Option<&str>`。
#[derive(Clone, Copy, Debug, Default)]
pub struct Scope<'a> {
    pub source: Option<&'a str>,
    pub device: Option<&'a str>,
}

impl<'a> From<Option<&'a str>> for Scope<'a> {
    fn from(source: Option<&'a str>) -> Self {
        Self { source, device: None }
    }
}

impl Scope<'_> {
    fn matches(&self, r: &Row) -> bool {
        self.source
            .is_none_or(|s| s.eq_ignore_ascii_case("ALL") || r.source.eq_ignore_ascii_case(s))
            && self
                .device
                .is_none_or(|d| r.device.as_deref().is_some_and(|x| same_name(x, d)))
    }
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(default)]
pub struct ExpectRequest {
    pub after: Option<u64>,
    pub session: Option<String>,
    pub pattern: Option<String>,
    pub patterns: Option<Vec<String>>,
    pub fail_patterns: Option<Vec<String>>,
    pub regex: bool,
    pub source: Option<String>,
    /// 只看某个设备的日志。
    pub log_device: Option<String>,
    pub epoch: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub on_timeout_diagnose: Option<bool>,
}

pub fn normalize_log_template(text: &str) -> String {
    static RES: OnceLock<[Regex; 3]> = OnceLock::new();
    let [hex_re, float_re, int_re] = RES.get_or_init(|| {
        [
            Regex::new(r"0x[0-9a-fA-F]+").unwrap(),
            Regex::new(r"(^|[^A-Za-z_])-?\d+\.\d+").unwrap(),
            Regex::new(r"(^|[^A-Za-z_])-?\d+").unwrap(),
        ]
    });
    let step1 = hex_re.replace_all(text.trim(), "<HEX>");
    let step2 = float_re.replace_all(&step1, "${1}<NUM>");
    int_re.replace_all(&step2, "${1}<NUM>").into_owned()
}

/// 常见启动横幅：Zephyr / ESP / U-Boot / 自研固件的 “Booting…”、“reset reason…” 等。
fn default_boot_banner() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)\bboot(ing|ed)\b|\bbootloader\b.*(v?\d|start)|\bu-boot\s+\d",
            r"|\breset\s*(cause|reason|source)\b|^\s*rst:0x|^ets [a-z]{3} ",
            r"|\bsystem\s+(start(ed|ing|up)?|boot)\b|\bpower[- ]?on reset\b",
            r"|系统启动|上电启动|开机|复位(原因|源)"
        ))
        .unwrap()
    })
}

pub fn is_crash_or_assert_line(text: &str) -> bool {
    // ESP32 崩溃时的寄存器行：Xtensa 为 `PC      : 0x…`，RISC-V 为 `MEPC    : 0x…`。
    static ESP_PC: OnceLock<Regex> = OnceLock::new();
    if ESP_PC.get_or_init(|| Regex::new(r"^\s*(PC|MEPC)\s*:\s*0x").unwrap()).is_match(text) {
        return true;
    }
    let low = text.to_ascii_lowercase();
    (low.contains("0x") || low.contains("fault"))
        && (low.contains("hardfault")
            || low.contains("busfault")
            || low.contains("usagefault")
            || low.contains("memmanage")
            || low.contains("assert")
            || low.contains("panic")
            || low.contains("fatal")
            || low.contains("backtrace"))
}

#[derive(Default)]
struct ResetTracker {
    /// 本轮（上次上位机复位之后）已出现过的启动横幅模板；首次出现属于正常启动。
    banners_seen: HashSet<String>,
    recent: VecDeque<(u64, String)>,
    count: u64,
    last_ms: u64,
    loop_alerted: bool,
}

impl ResetTracker {
    /// 上位机主动复位/烧录后，之前累计的自行重启不再有效；累计次数保留。
    fn begin_round(&mut self) {
        self.banners_seen.clear();
        self.recent.clear();
        self.loop_alerted = false;
    }
}

struct SessionInner {
    id: String,
    label: String,
    out_dir: PathBuf,
    path: PathBuf,
    epoch: u64,
    next_id: u64,
    unflushed: usize,
    /// 上位机最近一次动作（发送、复位、烧录、打标记）之前的最后一行，作为断言的默认起点。
    action_anchor: u64,
    boot_banner: Option<Regex>,
    /// 各设备的重启检测，键为设备名；单设备时为空串。
    resets: BTreeMap<String, ResetTracker>,
    probe_device: Option<String>,
    uart_device: Option<String>,
    /// (行 id, 该行在 JSONL 中的起始偏移)，按 id 递增。
    disk_index: Vec<(u64, u64)>,
    disk_pos: u64,
    write_error: Option<String>,
    rows: VecDeque<Row>,
}

impl SessionInner {
    fn new(id: String, label: String, out_dir: PathBuf, path: PathBuf) -> Self {
        Self {
            id,
            label,
            out_dir,
            path,
            epoch: 1,
            next_id: 1,
            unflushed: 0,
            action_anchor: 0,
            boot_banner: None,
            resets: BTreeMap::new(),
            probe_device: None,
            uart_device: None,
            disk_index: Vec::new(),
            disk_pos: 0,
            write_error: None,
            rows: VecDeque::new(),
        }
    }

    /// 第一条 id > cursor 的行必然位于该偏移之后。
    fn seek_offset(&self, cursor: u64) -> u64 {
        let i = self.disk_index.partition_point(|(id, _)| *id <= cursor + 1);
        i.checked_sub(1).map_or(0, |i| self.disk_index[i].1)
    }

    fn link_device(&self, link: Link) -> Option<&String> {
        match link {
            Link::Probe => self.probe_device.as_ref(),
            Link::Uart => self.uart_device.as_ref(),
        }
    }

    /// 上位机主动复位/烧录：开始新一轮。只影响被复位的设备，未指明时影响全部。
    fn begin_host_reset(&mut self, device: Option<&str>) {
        self.epoch += 1;
        self.action_anchor = self.next_id - 1;
        for (name, tracker) in &mut self.resets {
            if device.is_none_or(|d| same_name(d, name)) {
                tracker.begin_round();
            }
        }
    }

    /// 记录一次设备自行重启，返回需要写入日志的提示。
    fn note_device_reset(&mut self, device: Option<&str>, signal: String, now: u64) -> Option<String> {
        let t = self.resets.entry(device.unwrap_or_default().to_owned()).or_default();
        t.recent.push_back((now, signal.clone()));
        while t
            .recent
            .front()
            .is_some_and(|(ts, _)| now.saturating_sub(*ts) > RESET_LOOP_WINDOW_MS)
        {
            t.recent.pop_front();
        }
        // 同一次重启可能打印多行横幅，也可能同时被内核标志捕获，2 秒内只算一次。
        let is_new = now.saturating_sub(t.last_ms) > 2_000;
        if is_new {
            t.count += 1;
        }
        t.last_ms = now;

        let who = device.map_or_else(|| "设备".to_owned(), |d| format!("「{d}」"));
        let hits = t.recent.iter().filter(|(_, s)| *s == signal).count();
        if hits >= RESET_LOOP_THRESHOLD && !t.loop_alerted {
            t.loop_alerted = true;
            return Some(format!(
                "⚠ 检测到{who}在 {} 秒内自行重启 >= {} 次（疑似看门狗 / HardFault 重启循环）",
                RESET_LOOP_WINDOW_MS / 1000,
                RESET_LOOP_THRESHOLD
            ));
        }
        is_new.then(|| format!("⚠ {who}自行重启（非上位机触发），本次会话累计 {} 次", t.count))
    }
}

fn disk_rows(path: &Path, offset: u64) -> impl Iterator<Item = Row> {
    let reader = File::open(path).ok().and_then(|mut f| {
        f.seek(SeekFrom::Start(offset)).ok()?;
        Some(BufReader::with_capacity(64 * 1024, f))
    });
    reader
        .into_iter()
        .flat_map(|r| r.lines().map_while(Result::ok))
        .filter_map(|line| serde_json::from_str::<Row>(&line).ok())
}

/// 上位机自己发出的内容不能算作设备的响应，除非明确要求匹配 SYS 流。
fn is_own_tx(row: &Row, source: Option<&str>) -> bool {
    row.direction.as_deref() == Some("tx") && !source.is_some_and(|s| s.eq_ignore_ascii_case("SYS"))
}

pub struct SessionStore {
    inner: Mutex<SessionInner>,
    writer: Mutex<BufWriter<File>>,
    notify: Condvar,
}

impl Drop for SessionStore {
    fn drop(&mut self) {
        if let Ok(mut w) = self.writer.lock() {
            let _ = w.flush();
        }
    }
}

impl SessionStore {
    pub fn new(out_dir: PathBuf, label: &str) -> io::Result<Self> {
        fs::create_dir_all(&out_dir)?;
        let out_dir = keil::clean_canonical_path(fs::canonicalize(&out_dir).unwrap_or(out_dir));
        let id = format!("{}-{}", now_ms(), std::process::id());
        let path = out_dir.join(format!("{id}.jsonl"));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        Ok(Self {
            inner: Mutex::new(SessionInner::new(id, label.to_owned(), out_dir, path)),
            writer: Mutex::new(BufWriter::with_capacity(16 * 1024, file)),
            notify: Condvar::new(),
        })
    }

    pub fn push(
        &self,
        source: String,
        channel: Option<u32>,
        channel_name: Option<String>,
        raw_text: String,
        bump_epoch: bool,
    ) -> Row {
        let direction = matches!(source.as_str(), "RTT" | "UART" | "SWO").then(|| "rx".to_owned());
        self.push_with_direction(source, direction, channel, channel_name, raw_text, bump_epoch)
    }

    /// 写入一条与某条链路有关的系统消息，归到该链路所属的设备。
    pub fn push_link_event(&self, link: Link, text: String, bump_epoch: bool) -> Row {
        let device = self.link_device(link);
        self.push_device_event(device, text, bump_epoch)
    }

    fn push_device_event(&self, device: Option<String>, text: String, bump_epoch: bool) -> Row {
        self.push_row("SYS".into(), device, None, None, None, text, bump_epoch)
    }

    pub fn push_with_direction(
        &self,
        source: String,
        direction: Option<String>,
        channel: Option<u32>,
        channel_name: Option<String>,
        raw_text: String,
        bump_epoch: bool,
    ) -> Row {
        let link = Link::of_source(&source).or_else(|| {
            // 上位机发送的内容记在 SYS 下，通道名标明了发往哪条链路。
            direction.as_ref()?;
            Some(if channel_name.as_deref() == Some("UART") { Link::Uart } else { Link::Probe })
        });
        let device = link.and_then(|l| self.link_device(l));
        self.push_row(source, device, direction, channel, channel_name, raw_text, bump_epoch)
    }

    pub fn link_device(&self, link: Link) -> Option<String> {
        self.inner.lock().unwrap().link_device(link).cloned()
    }

    pub fn set_link_device(&self, link: Link, device: Option<String>) {
        let mut st = self.inner.lock().unwrap();
        match link {
            Link::Probe => st.probe_device = device,
            Link::Uart => st.uart_device = device,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_row(
        &self,
        source: String,
        device: Option<String>,
        direction: Option<String>,
        channel: Option<u32>,
        channel_name: Option<String>,
        raw_text: String,
        bump_epoch: bool,
    ) -> Row {
        let clean = strip_ansi(&raw_text);
        let raw = (clean != raw_text).then_some(raw_text);
        let (row, alerts) = {
            let mut st = self.inner.lock().unwrap();
            if bump_epoch {
                st.begin_host_reset(device.as_deref());
            }
            let reset_alert = if direction.as_deref() == Some("rx") {
                Self::detect_boot_banner(&mut st, device.as_deref(), &source, &clean)
            } else {
                None
            };
            let flush = bump_epoch || source == "SYS";
            let (row, io_alert) =
                self.append(&mut st, source, device.clone(), direction, channel, channel_name, clean, raw, flush);
            (row, [reset_alert, io_alert])
        };
        for text in alerts.into_iter().flatten() {
            self.push_device_alert(device.clone(), text);
        }
        self.notify.notify_all();
        row
    }

    fn detect_boot_banner(st: &mut SessionInner, device: Option<&str>, source: &str, text: &str) -> Option<String> {
        let hit = match st.boot_banner.as_ref() {
            Some(re) => re.is_match(text),
            None => default_boot_banner().is_match(text),
        };
        if !hit {
            return None;
        }
        // ESP32 把复位原因写在同一行（POWERON / TG0WDT_SYS_RST…），原因不同也是同一种启动横幅；
        // 深度睡眠唤醒同样会打印，但属于正常工作流程。
        let template = match text.trim_start().strip_prefix("rst:0x") {
            Some(cause) if cause.to_ascii_uppercase().contains("SLEEP") => return None,
            Some(_) => "rst".to_owned(),
            None => normalize_log_template(text),
        };
        let key = format!("{source}|{template}");
        let tracker = st.resets.entry(device.unwrap_or_default().to_owned()).or_default();
        if tracker.banners_seen.insert(key.clone()) {
            return None;
        }
        st.note_device_reset(device, key, now_ms())
    }

    /// 调试后端读到内核复位标志（DHCSR.S_RESET_ST）且不是上位机触发时调用。
    pub fn note_core_reset(&self) {
        let (device, alert) = {
            let mut st = self.inner.lock().unwrap();
            let device = st.probe_device.clone();
            let alert = st.note_device_reset(device.as_deref(), "core".into(), now_ms());
            (device, alert)
        };
        if let Some(text) = alert {
            self.push_device_alert(device, text);
        }
    }

    pub fn set_boot_banner(&self, pattern: Option<&str>) -> Result<(), String> {
        let re = match pattern.map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => Some(Regex::new(p).map_err(|e| format!("启动横幅正则无效：{e}"))?),
            None => None,
        };
        let mut st = self.inner.lock().unwrap();
        st.boot_banner = re;
        for tracker in st.resets.values_mut() {
            tracker.banners_seen.clear();
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn append(
        &self,
        st: &mut SessionInner,
        source: String,
        device: Option<String>,
        direction: Option<String>,
        channel: Option<u32>,
        channel_name: Option<String>,
        text: String,
        raw: Option<String>,
        flush: bool,
    ) -> (Row, Option<String>) {
        let row = Row {
            id: st.next_id,
            ts: now_ms(),
            epoch: st.epoch,
            source,
            device,
            direction,
            channel,
            channel_name,
            text,
            raw,
        };
        st.next_id += 1;
        if st.rows.len() == RETAIN {
            st.rows.pop_front();
        }
        st.rows.push_back(row.clone());

        let mut alert = None;
        if let Ok(mut bytes) = serde_json::to_vec(&row) {
            bytes.push(b'\n');
            // 出过写盘错误后文件偏移不再可信，保留已有索引但不再追加。
            if st.write_error.is_none() && (row.id - 1) % DISK_INDEX_STRIDE == 0 {
                st.disk_index.push((row.id, st.disk_pos));
            }
            st.disk_pos += bytes.len() as u64;
            st.unflushed += 1;
            let mut w = self.writer.lock().unwrap();
            let mut res = w.write_all(&bytes);
            if res.is_ok() && (flush || st.unflushed >= 32) {
                res = w.flush();
                st.unflushed = 0;
            }
            alert = Self::track_write_result(st, res);
        }
        (row, alert)
    }

    fn track_write_result(st: &mut SessionInner, res: io::Result<()>) -> Option<String> {
        match res {
            Err(e) if st.write_error.is_none() => {
                st.write_error = Some(e.to_string());
                Some(format!(
                    "⚠ 日志写入磁盘失败：{e}。后续日志只保留在内存（最近 {RETAIN} 行），请检查磁盘空间：{}",
                    st.path.display()
                ))
            }
            _ => None,
        }
    }

    fn push_internal_alert(&self, text: String) -> Row {
        self.push_device_alert(None, text)
    }

    fn push_device_alert(&self, device: Option<String>, text: String) -> Row {
        let row = {
            let mut st = self.inner.lock().unwrap();
            self.append(&mut st, "SYS".into(), device, None, None, None, text, None, true).0
        };
        self.notify.notify_all();
        row
    }

    /// 把缓冲区写到磁盘；没有新内容时不产生 IO。由后台线程每秒调用一次。
    pub fn flush_writer(&self) {
        let alert = {
            let mut st = self.inner.lock().unwrap();
            if st.unflushed == 0 {
                return;
            }
            let res = self.writer.lock().unwrap().flush();
            st.unflushed = 0;
            Self::track_write_result(&mut st, res)
        };
        if let Some(text) = alert {
            self.push_internal_alert(text);
        }
    }

    /// 记录「上位机动作」发生点。断言默认只看此后的日志，避免命中上一轮的旧输出。
    pub fn mark_action(&self) {
        let mut st = self.inner.lock().unwrap();
        st.action_anchor = st.next_id - 1;
    }

    pub fn resolve_after(&self, after: Option<u64>, session: Option<&str>) -> u64 {
        let st = self.inner.lock().unwrap();
        if session.is_some_and(|s| s != st.id) {
            return 0;
        }
        after.unwrap_or(st.action_anchor)
    }

    pub fn epoch(&self) -> u64 {
        self.inner.lock().unwrap().epoch
    }

    /// 复位/烧录的 Epoch 事件经由通道异步入库，返回前等它落定，
    /// 否则紧跟着的断言可能仍以旧固件的日志为起点。
    pub fn wait_epoch_after(&self, previous: u64, timeout: Duration) {
        let st = self.inner.lock().unwrap();
        let _ = self
            .notify
            .wait_timeout_while(st, timeout, |st| st.epoch <= previous);
    }

    /// 录制目录超过上限时从最旧的开始删除，绝不触碰当前录制。返回写入日志的说明。
    pub fn enforce_recordings_limit(&self, max_mb: u64) -> Option<String> {
        let (dir, active) = {
            let st = self.inner.lock().unwrap();
            (st.out_dir.clone(), st.path.clone())
        };
        let mut files: Vec<(SystemTime, u64, PathBuf)> = fs::read_dir(&dir)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("jsonl")))
            .filter_map(|p| {
                let meta = p.metadata().ok()?;
                Some((meta.modified().ok()?, meta.len(), p))
            })
            .collect();
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        if max_mb == 0 {
            return (total > RECORDINGS_HINT_BYTES).then(|| {
                format!(
                    "录制目录已占用 {:.1} GB（{}），可在配置中设置 recordings_max_mb 自动清理最旧的录制",
                    total as f64 / f64::from(1 << 30),
                    dir.display()
                )
            });
        }
        let limit = max_mb.saturating_mul(1 << 20);
        files.sort_by_key(|f| f.0);
        let mut removed = 0usize;
        for (_, size, path) in files {
            if total <= limit {
                break;
            }
            if path != active && fs::remove_file(&path).is_ok() {
                total -= size;
                removed += 1;
            }
        }
        (removed > 0).then(|| format!("录制目录超过 {max_mb} MB 上限，已删除最旧的 {removed} 个录制文件"))
    }

    pub fn set_label(&self, label: &str) {
        let mut st = self.inner.lock().unwrap();
        st.label = label.to_owned();
    }

    pub fn mark_session(&self, tag: Option<&str>, new_file: bool) -> io::Result<Value> {
        let (session_id, epoch, path_str) = {
            let mut st = self.inner.lock().unwrap();
            if new_file {
                let id = format!("{}-{}", now_ms(), std::process::id());
                let path = st.out_dir.join(format!("{id}.jsonl"));
                let file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)?;
                let mut w = self.writer.lock().unwrap();
                let _ = w.flush();
                *w = BufWriter::with_capacity(16 * 1024, file);
                let banner = st.boot_banner.take();
                let links = (st.probe_device.take(), st.uart_device.take());
                *st = SessionInner::new(id, st.label.clone(), st.out_dir.clone(), path);
                st.boot_banner = banner;
                (st.probe_device, st.uart_device) = links;
            } else {
                st.epoch += 1;
                st.action_anchor = st.next_id - 1;
            }
            (st.id.clone(), st.epoch, st.path.display().to_string())
        };

        let marker = match tag.map(str::trim).filter(|s| !s.is_empty()) {
            Some(t) => format!("=== EPOCH {epoch}: {t} ==="),
            None => format!("=== EPOCH {epoch} ==="),
        };
        let row = self.push("SYS".into(), None, None, marker, false);
        Ok(json!({
            "session": session_id,
            "epoch": epoch,
            "file": path_str,
            "marker_id": row.id,
        }))
    }

    pub fn meta(&self) -> Value {
        let st = self.inner.lock().unwrap();
        let first = st.rows.front().map_or(1, |r| r.id);
        let last = st.rows.back().map_or(0, |r| r.id);
        let looping: Vec<&String> = st
            .resets
            .iter()
            .filter(|(_, t)| t.loop_alerted && now_ms().saturating_sub(t.last_ms) <= RESET_LOOP_WINDOW_MS)
            .map(|(name, _)| name)
            .collect();
        json!({
            "session": st.id,
            "label": st.label,
            "file": st.path.display().to_string(),
            "epoch": st.epoch,
            "first": first,
            "last": last,
            "in_memory": st.rows.len(),
            "reset_loop_detected": !looping.is_empty(),
            "reset_loop_devices": looping,
            "device_reset_count": st.resets.values().map(|t| t.count).sum::<u64>(),
            "write_error": st.write_error,
        })
    }

    pub fn query_page(&self, q: &LogQuery) -> Value {
        let tail_count = q.tail.map(|t| t.clamp(1, MAX_BATCH));
        let (session_id, label, path, epoch, first_mem, last, cursor, limit, needs_disk, disk_offset, fast_mem) = {
            let st = self.inner.lock().unwrap();
            let first_mem = st.rows.front().map_or(1, |r| r.id);
            let last = st.rows.back().map_or(0, |r| r.id);
            let cursor = if q.after > last || q.session.as_ref().is_some_and(|id| id != &st.id) {
                0
            } else {
                q.after
            };
            let limit = if q.limit == 0 {
                DEFAULT_BATCH
            } else {
                q.limit.min(MAX_BATCH)
            };
            let needs_disk = tail_count.is_none() && cursor + 1 < first_mem && st.path.is_file();
            let fast_mem = if needs_disk {
                None
            } else if let Some(tn) = tail_count {
                let mut rev_matched = Vec::new();
                let mut bytes = 0usize;
                for r in st.rows.iter().rev() {
                    if Self::row_matches_query(r, cursor, q) {
                        let mut row = r.clone();
                        if !q.include_raw || q.compact {
                            row.raw = None;
                        }
                        bytes += row.text.len();
                        rev_matched.push(row);
                        if rev_matched.len() >= tn || bytes >= 512 * 1024 {
                            break;
                        }
                    }
                }
                rev_matched.reverse();
                Some(rev_matched)
            } else {
                let mut matched = Vec::new();
                let mut bytes = 0usize;
                for r in &st.rows {
                    if Self::row_matches_query(r, cursor, q) {
                        let mut row = r.clone();
                        if !q.include_raw || q.compact {
                            row.raw = None;
                        }
                        bytes += row.text.len();
                        matched.push(row);
                        if matched.len() >= limit || bytes >= 512 * 1024 {
                            break;
                        }
                    }
                }
                Some(matched)
            };
            (
                st.id.clone(),
                st.label.clone(),
                st.path.clone(),
                st.epoch,
                first_mem,
                last,
                cursor,
                limit,
                needs_disk,
                st.seek_offset(cursor),
                fast_mem,
            )
        };

        let make_resp = |rows: Vec<Row>, from_disk: bool| {
            let mut obj = json!({
                "session": session_id,
                "label": label,
                "file": path.display().to_string(),
                "epoch": epoch,
                "first": first_mem,
                "last": last,
                "from_disk": from_disk,
                "rows": rows,
            });
            if q.compact {
                let lines: Vec<String> = obj["rows"]
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .map(|r| {
                                let id = r["id"].as_u64().unwrap_or(0);
                                let src = r["source"].as_str().unwrap_or("");
                                let dir = r["direction"].as_str();
                                let ch_name = r["channel_name"].as_str();
                                let txt = r["text"].as_str().unwrap_or("");
                                let src = &match r["device"].as_str() {
                                    Some(d) => format!("{d} {src}"),
                                    None => src.to_owned(),
                                };
                                let is_sys = r["source"] == "SYS";
                                match dir {
                                    Some("tx") if is_sys => {
                                        let label = match (r["device"].as_str(), ch_name) {
                                            (Some(d), Some(c)) => format!("{d} {c}"),
                                            (None, Some(c)) => c.to_owned(),
                                            _ => src.clone(),
                                        };
                                        format!("[#{id} {label} TX] {txt}")
                                    }
                                    Some("rx") => {
                                        if r["source"] == "RTT" {
                                            if let Some(ch) = r["channel"].as_u64() {
                                                return format!("[#{id} {src}#{ch} RX] {txt}");
                                            }
                                        }
                                        format!("[#{id} {src} RX] {txt}")
                                    }
                                    _ => format!("[#{id} {src}] {txt}"),
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                obj["compact_lines"] = json!(lines);
            }
            obj
        };

        if let Some(matched) = fast_mem {
            return make_resp(matched, false);
        }

        // Flush buffered writes, then scan disk JSONL without holding `inner` or `writer` locks.
        self.flush_writer();
        let mut matched = Vec::new();
        let mut bytes = 0usize;
        for mut row in disk_rows(&path, disk_offset) {
            if Self::row_matches_query(&row, cursor, q) {
                if !q.include_raw || q.compact {
                    row.raw = None;
                }
                bytes += row.text.len();
                matched.push(row);
                if matched.len() >= limit || bytes >= 512 * 1024 {
                    break;
                }
            }
        }

        make_resp(matched, needs_disk)
    }

    fn row_matches_query(r: &Row, cursor: u64, q: &LogQuery) -> bool {
        if r.id <= cursor {
            return false;
        }
        if let Some(ep) = q.epoch {
            if r.epoch != ep {
                return false;
            }
        }
        let scope = Scope { source: q.source.as_deref(), device: q.device.as_deref() };
        if !scope.matches(r) {
            return false;
        }
        if let Some(ch) = q.channel {
            if r.channel != Some(ch) {
                return false;
            }
        }
        if let Some(ref needle) = q.contains {
            if !needle.is_empty()
                && !r
                    .text
                    .to_ascii_lowercase()
                    .contains(&needle.to_ascii_lowercase())
            {
                return false;
            }
        }
        true
    }

    pub fn list_sessions(&self) -> io::Result<Value> {
        let (out_dir, active_path) = {
            let st = self.inner.lock().unwrap();
            (st.out_dir.clone(), st.path.clone())
        };
        self.flush_writer();

        let mut items = Vec::new();
        if let Ok(entries) = fs::read_dir(&out_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"))
                {
                    let Ok(meta) = entry.metadata() else {
                        continue;
                    };
                    let modified_ms = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let fname = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_owned();
                    let is_active = p == active_path;
                    items.push((
                        modified_ms,
                        json!({
                            "file": fname,
                            "path": p.display().to_string(),
                            "size_bytes": meta.len(),
                            "modified_ms": modified_ms,
                            "active": is_active,
                        }),
                    ));
                }
            }
        }
        items.sort_by(|a, b| b.0.cmp(&a.0));
        let sessions: Vec<Value> = items.into_iter().map(|(_, v)| v).collect();
        Ok(json!({
            "dir": out_dir.display().to_string(),
            "sessions": sessions,
        }))
    }

    pub fn read_session_file(
        &self,
        file_arg: &str,
        offset: usize,
        limit: usize,
        source_filter: Option<&str>,
        contains: Option<&str>,
    ) -> Result<Value, String> {
        let out_dir = {
            let st = self.inner.lock().unwrap();
            st.out_dir.clone()
        };
        let trimmed = file_arg.trim();
        if trimmed.is_empty() {
            return Err("file 参数不能为空".to_owned());
        }
        let requested = Path::new(trimmed);
        let target = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            // Only allow bare filenames inside out_dir (reject `..` path traversal).
            if trimmed.contains("..") || trimmed.contains('/') || trimmed.contains('\\') {
                return Err("非法的会话文件名".to_owned());
            }
            out_dir.join(trimmed)
        };

        let canon_dir =
            keil::clean_canonical_path(out_dir.canonicalize().unwrap_or_else(|_| out_dir.clone()));
        let canon_target = keil::clean_canonical_path(
            target
                .canonicalize()
                .map_err(|e| format!("会话文件不存在 ({}): {e}", target.display()))?,
        );
        if !canon_target.starts_with(&canon_dir) {
            return Err("禁止读取录制目录之外的文件".to_owned());
        }

        self.flush_writer();
        let file = File::open(&canon_target)
            .map_err(|e| format!("打开会话文件失败 ({}): {e}", canon_target.display()))?;
        let reader = BufReader::new(file);
        let limit = limit.clamp(1, 2000);
        let needle_lower = contains
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let mut rows = Vec::new();
        let mut matched_idx = 0usize;
        let mut total_bytes = 0usize;
        for line_res in reader.lines() {
            let Ok(line) = line_res else {
                continue;
            };
            let Ok(mut row) = serde_json::from_str::<Row>(&line) else {
                continue;
            };
            if let Some(src) = source_filter.filter(|s| !s.eq_ignore_ascii_case("ALL")) {
                let is_tx_target = row.source == "SYS"
                    && (row.direction.as_deref() == Some("tx")
                        || row.text.starts_with("TX UART ")
                        || row.text.starts_with("TX RTT"))
                    && ((src.eq_ignore_ascii_case("UART")
                        && (row.channel_name.as_deref() == Some("UART")
                            || row.text.starts_with("TX UART ")))
                        || (src.eq_ignore_ascii_case("RTT")
                            && (row
                                .channel_name
                                .as_deref()
                                .is_some_and(|n| n.starts_with("RTT"))
                                || row.text.starts_with("TX RTT"))));
                if !row.source.eq_ignore_ascii_case(src) && !is_tx_target {
                    continue;
                }
            }
            if let Some(ref nd) = needle_lower {
                if !row.text.to_ascii_lowercase().contains(nd) {
                    continue;
                }
            }
            if matched_idx >= offset && rows.len() < limit && total_bytes < 768 * 1024 {
                row.raw = None;
                total_bytes += row.text.len();
                rows.push(row);
            }
            matched_idx += 1;
        }

        let next_offset = offset + rows.len();
        let has_more = next_offset < matched_idx;
        Ok(json!({
            "file": canon_target.file_name().and_then(|s| s.to_str()).unwrap_or(""),
            "path": canon_target.display().to_string(),
            "offset": offset,
            "limit": limit,
            "total_matched": matched_idx,
            "has_more": has_more,
            "next_offset": has_more.then_some(next_offset),
            "rows": rows,
        }))
    }

    pub fn wait_for_match<'a>(
        &self,
        after: u64,
        pattern: &str,
        use_regex: bool,
        scope: impl Into<Scope<'a>>,
        epoch: Option<u64>,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        let scope = scope.into();
        let re = if use_regex {
            Some(Regex::new(pattern).map_err(|e| format!("正则表达式无效：{e}"))?)
        } else {
            None
        };
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(50, 120_000));

        let row_matches = |r: &Row, min_id: u64| -> bool {
            if r.id <= min_id || is_own_tx(r, scope.source) {
                return false;
            }
            if let Some(ep) = epoch {
                if r.epoch != ep {
                    return false;
                }
            }
            if !scope.matches(r) {
                return false;
            }
            match &re {
                Some(rx) => rx.is_match(&r.text),
                None => r.text.contains(pattern),
            }
        };

        let (initial_scan_from, disk_snapshot) = {
            let st = self.inner.lock().unwrap();
            let last = st.rows.back().map_or(0, |r| r.id);
            let first_mem = st.rows.front().map_or(1, |r| r.id);
            let scan_from = if after > last { 0 } else { after };
            let snap = if scan_from + 1 < first_mem && st.path.is_file() {
                Some((st.id.clone(), st.epoch, st.path.clone(), first_mem, last, st.seek_offset(scan_from)))
            } else {
                None
            };
            (scan_from, snap)
        };

        let mut scan_from = initial_scan_from;
        if let Some((session_id, cur_epoch, path, first_mem, last_snap, offset)) = disk_snapshot {
            self.flush_writer();
            let mut recent: VecDeque<Row> = VecDeque::with_capacity(30);
            for row in disk_rows(&path, offset).skip_while(|r| r.id <= scan_from) {
                if row.id >= first_mem {
                    break;
                }
                if recent.len() == 30 {
                    recent.pop_front();
                }
                recent.push_back(row.clone());
                if row_matches(&row, scan_from) {
                    return Ok(json!({
                        "matched": true,
                        "from_disk": true,
                        "session": session_id,
                        "epoch": cur_epoch,
                        "matched_row": row,
                        "recent_rows": recent,
                        "last": last_snap,
                    }));
                }
            }
            scan_from = scan_from.max(first_mem.saturating_sub(1));
        }

        let mut st = self.inner.lock().unwrap();
        loop {
            if let Some(hit) = st.rows.iter().find(|r| row_matches(r, scan_from)).cloned() {
                let tail: Vec<Row> = st
                    .rows
                    .iter()
                    .filter(|r| r.id > scan_from && r.id <= hit.id)
                    .rev()
                    .take(30)
                    .cloned()
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                return Ok(json!({
                    "matched": true,
                    "session": st.id,
                    "epoch": st.epoch,
                    "matched_row": hit,
                    "recent_rows": tail,
                    "last": st.rows.back().map_or(0, |r| r.id),
                }));
            }
            let last_seen = st.rows.back().map_or(scan_from, |r| r.id);
            scan_from = scan_from.max(last_seen);
            let now = Instant::now();
            if now >= deadline {
                let tail: Vec<Row> = st.rows.iter().rev().take(20).cloned().collect::<Vec<_>>().into_iter().rev().collect();
                return Ok(json!({
                    "matched": false,
                    "timed_out": true,
                    "session": st.id,
                    "epoch": st.epoch,
                    "last": st.rows.back().map_or(0, |r| r.id),
                    "recent_rows": tail,
                }));
            }
            let (guard, _) = self.notify.wait_timeout(st, deadline - now).unwrap();
            st = guard;
        }
    }

    pub fn expect_logs<'a>(
        &self,
        patterns: &[String],
        fail_patterns: &[String],
        after: u64,
        use_regex: bool,
        scope: impl Into<Scope<'a>>,
        epoch: Option<u64>,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        let scope = scope.into();
        enum CompiledPat {
            Literal(String),
            Rx(Regex),
        }
        impl CompiledPat {
            fn is_match(&self, text: &str) -> bool {
                match self {
                    Self::Literal(s) => text.contains(s),
                    Self::Rx(rx) => rx.is_match(text),
                }
            }
        }
        let compile = |pats: &[String]| -> Result<Vec<(String, CompiledPat)>, String> {
            let mut out = Vec::with_capacity(pats.len());
            for p in pats {
                if p.trim().is_empty() {
                    continue;
                }
                let cp = if use_regex {
                    CompiledPat::Rx(Regex::new(p).map_err(|e| format!("无效正则 `{p}`: {e}"))?)
                } else {
                    CompiledPat::Literal(p.clone())
                };
                out.push((p.clone(), cp));
            }
            Ok(out)
        };
        let target_pats = compile(patterns)?;
        if target_pats.is_empty() {
            return Err("pattern / patterns 不能为空".into());
        }
        let fail_pats = compile(fail_patterns)?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(50, 120_000));

        let scope_ok = |r: &Row, min_id: u64| -> bool {
            if r.id <= min_id || is_own_tx(r, scope.source) {
                return false;
            }
            if let Some(ep) = epoch {
                if r.epoch != ep {
                    return false;
                }
            }
            if !scope.matches(r) {
                return false;
            }
            true
        };

        let mut step = 0usize;
        let mut matched_steps: Vec<Value> = Vec::new();

        let (initial_scan_from, disk_snapshot) = {
            let st = self.inner.lock().unwrap();
            let last = st.rows.back().map_or(0, |r| r.id);
            let first_mem = st.rows.front().map_or(1, |r| r.id);
            let scan_from = if after > last { 0 } else { after };
            let snap = if scan_from + 1 < first_mem && st.path.is_file() {
                Some((st.id.clone(), st.epoch, st.path.clone(), first_mem, last, st.seek_offset(scan_from)))
            } else {
                None
            };
            (scan_from, snap)
        };

        let mut scan_from = initial_scan_from;
        if let Some((session_id, cur_epoch, path, first_mem, last_snap, offset)) = disk_snapshot {
            self.flush_writer();
            let mut recent: VecDeque<Row> = VecDeque::with_capacity(30);
            for row in disk_rows(&path, offset) {
                if row.id >= first_mem {
                    break;
                }
                if !scope_ok(&row, scan_from) {
                    continue;
                }
                if recent.len() == 30 {
                    recent.pop_front();
                }
                recent.push_back(row.clone());
                if let Some((fp, _)) = fail_pats.iter().find(|(_, p)| p.is_match(&row.text)) {
                    return Ok(json!({
                        "matched": false,
                        "failed": true,
                        "fail_pattern": fp,
                        "failed_row": row,
                        "matched_steps": matched_steps,
                        "from_disk": true,
                        "session": session_id,
                        "epoch": cur_epoch,
                        "last": last_snap,
                        "recent_rows": recent,
                    }));
                }
                if target_pats[step].1.is_match(&row.text) {
                    matched_steps.push(json!({
                        "step": step,
                        "pattern": target_pats[step].0,
                        "row": row,
                    }));
                    step += 1;
                    if step == target_pats.len() {
                        return Ok(json!({
                            "matched": true,
                            "from_disk": true,
                            "session": session_id,
                            "epoch": cur_epoch,
                            "matched_row": row,
                            "matched_steps": matched_steps,
                            "recent_rows": recent,
                            "last": last_snap,
                        }));
                    }
                }
            }
            scan_from = scan_from.max(first_mem.saturating_sub(1));
        }

        let mut st = self.inner.lock().unwrap();
        loop {
            let mut scanned_up_to = scan_from;
            for r in &st.rows {
                if r.id <= scan_from {
                    continue;
                }
                scanned_up_to = r.id;
                if !scope_ok(r, scan_from) {
                    continue;
                }
                if let Some((fp, _)) = fail_pats.iter().find(|(_, p)| p.is_match(&r.text)) {
                    let tail: Vec<Row> = st
                        .rows
                        .iter()
                        .filter(|x| x.id <= r.id)
                        .rev()
                        .take(30)
                        .cloned()
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                        .collect();
                    return Ok(json!({
                        "matched": false,
                        "failed": true,
                        "fail_pattern": fp,
                        "failed_row": r,
                        "matched_steps": matched_steps,
                        "session": st.id,
                        "epoch": st.epoch,
                        "last": st.rows.back().map_or(0, |x| x.id),
                        "recent_rows": tail,
                    }));
                }
                if step < target_pats.len() && target_pats[step].1.is_match(&r.text) {
                    matched_steps.push(json!({
                        "step": step,
                        "pattern": target_pats[step].0,
                        "row": r,
                    }));
                    step += 1;
                    if step == target_pats.len() {
                        let tail: Vec<Row> = st
                            .rows
                            .iter()
                            .filter(|x| x.id <= r.id)
                            .rev()
                            .take(30)
                            .cloned()
                            .collect::<Vec<_>>()
                            .into_iter()
                            .rev()
                            .collect();
                        return Ok(json!({
                            "matched": true,
                            "session": st.id,
                            "epoch": st.epoch,
                            "matched_row": r,
                            "matched_steps": matched_steps,
                            "recent_rows": tail,
                            "last": st.rows.back().map_or(0, |x| x.id),
                        }));
                    }
                }
            }
            scan_from = scan_from.max(scanned_up_to);
            let now = Instant::now();
            if now >= deadline {
                let tail: Vec<Row> = st
                    .rows
                    .iter()
                    .rev()
                    .take(25)
                    .cloned()
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect();
                return Ok(json!({
                    "matched": false,
                    "timed_out": true,
                    "pending_pattern": target_pats.get(step).map(|(p, _)| p.as_str()),
                    "matched_steps": matched_steps,
                    "session": st.id,
                    "epoch": st.epoch,
                    "last": st.rows.back().map_or(0, |x| x.id),
                    "recent_rows": tail,
                }));
            }
            let (guard, _) = self.notify.wait_timeout(st, deadline - now).unwrap();
            st = guard;
        }
    }

    pub fn collect_rows_for_analysis<'a>(
        &self,
        epoch: Option<u64>,
        scope: impl Into<Scope<'a>>,
        max_rows: usize,
    ) -> Vec<Row> {
        let scope = scope.into();
        let matches = |r: &Row| {
            epoch.is_none_or(|ep| r.epoch == ep) && scope.matches(r)
        };
        let (path, first_mem, mut rows) = {
            let st = self.inner.lock().unwrap();
            let first_mem = st.rows.front().map_or(1, |r| r.id);
            let mem: VecDeque<Row> = st.rows.iter().filter(|r| matches(r)).cloned().collect();
            (st.path.clone(), first_mem, mem)
        };
        while rows.len() > max_rows {
            rows.pop_front();
        }
        let missing = max_rows - rows.len();
        if missing > 0 && first_mem > 1 && path.is_file() {
            self.flush_writer();
            // 只保留最近的 missing 行，长录制不会整份读进内存。
            let mut older: VecDeque<Row> = VecDeque::new();
            for row in disk_rows(&path, 0).take_while(|r| r.id < first_mem) {
                if matches(&row) {
                    if older.len() == missing {
                        older.pop_front();
                    }
                    older.push_back(row);
                }
            }
            older.append(&mut rows);
            rows = older;
        }
        rows.into()
    }

    pub fn summarize_logs<'a>(&self, epoch: Option<u64>, scope: impl Into<Scope<'a>>, max_rows: usize) -> Value {
        let rows = self.collect_rows_for_analysis(epoch, scope, max_rows.clamp(10, 10_000));
        struct TplAgg {
            source: String,
            count: usize,
            first_id: u64,
            last_id: u64,
            sample: String,
        }
        let mut by_tpl: BTreeMap<(String, String), TplAgg> = BTreeMap::new();
        let mut source_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut errors: Vec<Row> = Vec::new();
        let mut warnings: Vec<Row> = Vec::new();

        for r in &rows {
            *source_counts.entry(r.source.clone()).or_insert(0) += 1;
            let tpl = normalize_log_template(&r.text);
            let entry = by_tpl
                .entry((r.source.clone(), tpl))
                .or_insert_with(|| TplAgg {
                    source: r.source.clone(),
                    count: 0,
                    first_id: r.id,
                    last_id: r.id,
                    sample: r.text.clone(),
                });
            entry.count += 1;
            entry.last_id = r.id;

            let low = r.text.to_ascii_lowercase();
            if low.contains("hardfault")
                || low.contains("error")
                || low.contains("fatal")
                || low.contains("fail")
                || low.contains("assert")
            {
                if errors.len() < 20 {
                    errors.push(r.clone());
                }
            } else if low.contains("warn") || low.contains("超时") || low.contains("阻塞") {
                if warnings.len() < 20 {
                    warnings.push(r.clone());
                }
            }
        }

        let mut templates: Vec<Value> = by_tpl
            .into_iter()
            .map(|((_, tpl), agg)| {
                json!({
                    "source": agg.source,
                    "template": tpl,
                    "count": agg.count,
                    "first_id": agg.first_id,
                    "last_id": agg.last_id,
                    "sample": agg.sample,
                })
            })
            .collect();
        templates.sort_by(|a, b| {
            b["count"]
                .as_u64()
                .unwrap_or(0)
                .cmp(&a["count"].as_u64().unwrap_or(0))
        });
        let unique_templates = templates.len();
        templates.truncate(40);

        json!({
            "total_rows_analyzed": rows.len(),
            "unique_templates": unique_templates,
            "templates_truncated": unique_templates > templates.len(),
            "source_counts": source_counts,
            "top_templates": templates,
            "errors": errors,
            "warnings": warnings,
        })
    }

    pub fn compare_epochs<'a>(&self, epoch_a: u64, epoch_b: u64, scope: impl Into<Scope<'a>>) -> Value {
        let scope = scope.into();
        let rows_a = self.collect_rows_for_analysis(Some(epoch_a), scope, 10_000);
        let rows_b = self.collect_rows_for_analysis(Some(epoch_b), scope, 10_000);

        let group = |rows: &[Row]| -> BTreeMap<(String, String), (usize, String)> {
            let mut m = BTreeMap::new();
            for r in rows {
                let tpl = normalize_log_template(&r.text);
                let e = m
                    .entry((r.source.clone(), tpl))
                    .or_insert_with(|| (0usize, r.text.clone()));
                e.0 += 1;
            }
            m
        };

        let ma = group(&rows_a);
        let mb = group(&rows_b);

        let keys_a: BTreeSet<&(String, String)> = ma.keys().collect();
        let keys_b: BTreeSet<&(String, String)> = mb.keys().collect();

        let added_in_b: Vec<Value> = keys_b
            .difference(&keys_a)
            .take(30)
            .map(|k| {
                let (cnt, sample) = &mb[*k];
                json!({ "source": k.0, "template": k.1, "count_b": cnt, "sample": sample })
            })
            .collect();
        let missing_from_b: Vec<Value> = keys_a
            .difference(&keys_b)
            .take(30)
            .map(|k| {
                let (cnt, sample) = &ma[*k];
                json!({ "source": k.0, "template": k.1, "count_a": cnt, "sample": sample })
            })
            .collect();
        let count_changes: Vec<Value> = keys_a
            .intersection(&keys_b)
            .filter_map(|k| {
                let ca = ma[*k].0;
                let cb = mb[*k].0;
                (ca != cb).then(|| {
                    json!({
                        "source": k.0,
                        "template": k.1,
                        "count_a": ca,
                        "count_b": cb,
                    })
                })
            })
            .take(30)
            .collect();

        json!({
            "epoch_a": epoch_a,
            "epoch_b": epoch_b,
            "count_a": rows_a.len(),
            "count_b": rows_b.len(),
            "added_in_b": added_in_b,
            "missing_from_b": missing_from_b,
            "count_changes": count_changes,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(default)]
pub struct ConnectRequest {
    /// 仅 ESP32：true 接上 JTAG 调试器，false 断开，省略则保持现状。
    pub attach_debugger: Option<bool>,
    pub rtt_mode: Option<String>,
    pub probe_backend: Option<String>,
    pub probe_id: Option<String>,
    pub rtt_framing: Option<String>,
    pub uart_framing: Option<String>,
    pub jlink_dir: Option<String>,
    pub serial_number: Option<u32>,
    pub device: Option<String>,
    pub interface: Option<String>,
    pub speed_khz: Option<u32>,
    pub rtt_address: Option<String>,
    pub rtt_telnet_port: Option<u16>,
    pub uart_port: Option<String>,
    pub uart_baud: Option<u32>,
    pub uart_data_bits: Option<u8>,
    pub uart_parity: Option<String>,
    pub uart_stop_bits: Option<u8>,
    pub uart_dtr: Option<bool>,
    pub uart_rts: Option<bool>,
    pub uart_flow_control: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(default)]
pub struct SendRequest {
    pub target: String,
    pub channel: Option<u32>,
    pub text: Option<String>,
    pub hex: Option<String>,
    pub line_ending: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(default)]
pub struct BuildRequest {
    pub project_path: Option<String>,
    pub toolchain: Option<String>,
    pub target_name: Option<String>,
    pub uv4_path: Option<String>,
    pub custom_build_cmd: Option<String>,
    pub rebuild: bool,
    pub timeout_secs: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(default)]
pub struct FlashRequest {
    pub firmware_path: Option<String>,
    pub elf_path: Option<String>,
    pub map_path: Option<String>,
    pub base_addr: Option<String>,
    pub rtt_address: Option<String>,
    pub project_path: Option<String>,
    pub target_name: Option<String>,
    pub device: Option<String>,
    pub probe_backend: Option<String>,
    pub probe_id: Option<String>,
    pub serial_number: Option<u32>,
    pub interface: Option<String>,
    pub speed_khz: Option<u32>,
    pub jlink_dir: Option<String>,
    pub force: bool,
    /// 省略时采用设置中的“自动解除 / 自动加读保护”。
    pub unlock_protection: Option<bool>,
    pub lock_after: Option<bool>,
    /// 仅 ESP32：只写应用分区，不动引导程序、分区表和资源分区。
    pub app_only: bool,
    pub uart_port: Option<String>,
    pub flash_baud: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(default)]
pub struct DeviceRequest {
    /// list / add / switch / rename / remove
    pub action: String,
    pub name: String,
    pub new_name: Option<String>,
    /// 第一次添加设备时，现有设置归入的设备名。
    pub current_name: Option<String>,
}

/// 某个工程/目标自己的产物，绝不混入其他工程的文件。
#[derive(Clone, Debug, Default)]
struct Artifacts {
    firmware: Option<PathBuf>,
    elf: Option<PathBuf>,
    map: Option<PathBuf>,
    device: Option<String>,
    rtt_address: Option<String>,
    /// 最近一次编译失败的时间；早于它的产物属于旧代码。
    failed_build_ms: Option<u64>,
}

fn existing(path: Option<&str>) -> Option<PathBuf> {
    path.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_file())
}

fn is_elf_path(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| ["axf", "elf", "out"].iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// 显式指定 .hex/.bin 时，同名且不比它新的 ELF 才能用来定位 RTT 与符号。
fn companion_elf(firmware: &Path) -> Option<PathBuf> {
    if is_elf_path(firmware) {
        return Some(firmware.to_path_buf());
    }
    ["axf", "elf", "out"]
        .iter()
        .map(|ext| firmware.with_extension(ext))
        .find(|p| p.is_file() && keil::hex_is_current(firmware, p))
}

fn same_project(a: &str, b: &str, custom_cmd: Option<&str>) -> bool {
    let key = |raw: &str| {
        let file = detect_project_kind(Some(raw), None, custom_cmd)
            .map_or_else(|_| PathBuf::from(raw), |(_, p)| p);
        let full = keil::clean_canonical_path(fs::canonicalize(&file).unwrap_or(file));
        let text = full.to_string_lossy().into_owned();
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    };
    a.trim() == b.trim() || key(a) == key(b)
}

fn parse_int(raw: &str) -> Option<(i128, bool)> {
    let t = raw.trim();
    let (neg, body) = t.strip_prefix('-').map_or((false, t), |b| (true, b));
    let hex = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X"));
    let value = match hex {
        Some(h) => i128::from_str_radix(h, 16),
        None if t.eq_ignore_ascii_case("true") => Ok(1),
        None if t.eq_ignore_ascii_case("false") => Ok(0),
        None => body.parse::<i128>(),
    }
    .ok()?;
    Some((if neg { -value } else { value }, hex.is_some()))
}

/// 把用户输入编码为目标字节。类型省略时按符号大小推断；与符号大小不符时拒绝，避免改写相邻变量。
fn encode_variable(kind: Option<&str>, value: &str, sym_size: u64) -> Result<(Vec<u8>, u32), String> {
    let kind = kind.map(str::trim).filter(|s| !s.is_empty()).map(str::to_ascii_lowercase);
    let kind = match kind {
        Some(k) => k,
        None => {
            let looks_float = parse_int(value).is_none() && value.trim().parse::<f64>().is_ok();
            match (sym_size, looks_float) {
                (4, true) => "f32",
                (8, true) => "f64",
                (1, false) => "u8",
                (2, false) => "u16",
                (4, false) => "u32",
                (8, false) => "u64",
                (0, _) => return Err("符号表没有记录该变量的大小，请显式指定 type".into()),
                (n, _) => {
                    return Err(format!(
                        "该变量占 {n} 字节且值 `{value}` 无法推断类型，请指定 type（结构体/数组用 hex）"
                    ))
                }
            }
            .to_owned()
        }
    };
    if kind == "hex" {
        let bytes = parse_hex_bytes(value)?;
        if bytes.is_empty() {
            return Err("hex 数据为空".into());
        }
        if sym_size > 0 && bytes.len() as u64 > sym_size {
            return Err(format!(
                "写入 {} 字节超出变量大小 {sym_size} 字节，会改写相邻变量；确需如此请用 write_memory",
                bytes.len()
            ));
        }
        return Ok((bytes, 0));
    }
    let bytes: Vec<u8> = match kind.as_str() {
        "f32" | "float" => value
            .trim()
            .parse::<f32>()
            .map_err(|_| format!("无效 f32 值：{value}"))?
            .to_le_bytes()
            .to_vec(),
        "f64" | "double" => value
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("无效 f64 值：{value}"))?
            .to_le_bytes()
            .to_vec(),
        "bool" | "u8" | "i8" | "u16" | "i16" | "u32" | "i32" | "u64" | "i64" => {
            let signed = kind.starts_with('i');
            let bits: u32 = kind.trim_start_matches(['u', 'i']).parse().unwrap_or(8);
            let (v, is_hex) =
                parse_int(value).ok_or_else(|| format!("无效 {kind} 值：{value}"))?;
            // 有符号类型允许用十六进制直接写补码位模式。
            let max = if signed && !is_hex {
                (1i128 << (bits - 1)) - 1
            } else {
                (1i128 << bits) - 1
            };
            let min = if signed { -(1i128 << (bits - 1)) } else { 0 };
            if v < min || v > max {
                return Err(format!("{value} 超出 {kind} 范围"));
            }
            v.to_le_bytes()[..bits as usize / 8].to_vec()
        }
        other => {
            return Err(format!(
                "不支持的类型 `{other}`（bool/u8/i8/u16/i16/u32/i32/u64/i64/f32/f64/hex）"
            ))
        }
    };
    if sym_size > 0 && bytes.len() as u64 != sym_size {
        return Err(format!(
            "类型 {kind} 为 {} 字节，但该变量占 {sym_size} 字节，已拒绝写入；结构体成员/数组元素请用 write_memory 指定地址",
            bytes.len()
        ));
    }
    let width = if bytes.len() == 8 { 4 } else { bytes.len() as u32 };
    Ok((bytes, width))
}

type CachedSym = (PathBuf, Option<SystemTime>, ElfSymbolizer);

/// 该设备的当前工程是否为 ESP-IDF 工程（自定义编译命令除外）。
fn uses_esp_idf(cfg: &AppConfig) -> bool {
    cfg.toolchain.as_deref() != Some("custom") && cfg.project_path.as_deref().is_some_and(espidf::is_project)
}

fn is_esp32(cfg: &AppConfig) -> bool {
    cfg.device.as_deref().and_then(espidf::idf_target_name).is_some() || uses_esp_idf(cfg)
}

/// 乐鑫芯片的 IDF 目标名，如 `esp32s3`。以工程选定的为准，用户填写的型号常常只写 ESP32。
fn esp_target(cfg: &AppConfig) -> Option<String> {
    let project = cfg.project_path.as_deref().filter(|_| uses_esp_idf(cfg));
    project
        .and_then(espidf::project_chip)
        .or_else(|| cfg.device.as_deref().and_then(espidf::idf_target_name))
}

pub struct Daemon {
    pub store: Arc<SessionStore>,
    pub config_path: PathBuf,
    pub config: Mutex<AppConfig>,
    pub jlink: JLinkManager,
    pub probe_rs: ProbeRsManager,
    pub active_backend: Mutex<String>,
    pub uart: UartManager,
    pub telnet: TelnetRttManager,
    pub rtt_mode: Mutex<String>,
    pub rtt_raw_framing: AtomicBool,
    pub demo_active: Mutex<bool>,
    pub demo_stop: Mutex<Option<Arc<AtomicBool>>>,
    pub build_mutex: Mutex<()>,
    cached_env: Mutex<Option<(Option<String>, Option<String>, EnvironmentSummary)>>,
    cached_probes: Mutex<Option<(Option<String>, Vec<ProbeListEntry>, Option<String>)>>,
    cached_sym: Mutex<Option<CachedSym>>,
    cached_svd: Mutex<Option<(PathBuf, Arc<SvdIndex>)>>,
    /// (工程|目标, 用量)，只在同一目标的两次编译之间计算增量。
    prev_footprint: Mutex<Option<(String, MemoryFootprint)>>,
    flash_loop_guard: Mutex<(Option<String>, u32)>,
}

impl Daemon {
    pub fn start(out_dir: PathBuf, cfg_path: Option<PathBuf>, label: &str) -> io::Result<Arc<Self>> {
        let store = Arc::new(SessionStore::new(out_dir, label)?);
        let config_path = cfg_path.unwrap_or_else(default_config_path);
        let cfg = load_config(Some(&config_path));

        let (jlink_tx, jlink_rx) = mpsc::channel::<JLinkEvent>();
        let (stream_tx, stream_rx) = mpsc::channel::<StreamEvent>();

        let jlink = JLinkManager::spawn(jlink_tx.clone());
        let probe_rs = ProbeRsManager::spawn(jlink_tx);
        let uart = UartManager::spawn(stream_tx.clone());
        let telnet = TelnetRttManager::spawn(stream_tx);
        let rtt_raw = cfg.rtt_framing == "raw";

        let daemon = Arc::new(Self {
            store: store.clone(),
            config_path,
            config: Mutex::new(cfg),
            jlink,
            probe_rs,
            active_backend: Mutex::new("jlink_dll".into()),
            uart,
            telnet,
            rtt_mode: Mutex::new("direct".into()),
            rtt_raw_framing: AtomicBool::new(rtt_raw),
            demo_active: Mutex::new(false),
            demo_stop: Mutex::new(None),
            build_mutex: Mutex::new(()),
            cached_env: Mutex::new(None),
            cached_probes: Mutex::new(None),
            cached_sym: Mutex::new(None),
            cached_svd: Mutex::new(None),
            prev_footprint: Mutex::new(None),
            flash_loop_guard: Mutex::new((None, 0)),
        });

        {
            let cfg = daemon.config.lock().unwrap().clone();
            if let Err(e) = store.set_boot_banner(cfg.boot_banner_regex.as_deref()) {
                store.push_internal_alert(format!("⚠ {e}，已改用内置启动横幅规则"));
            }
            if let Some(note) = store.enforce_recordings_limit(cfg.recordings_max_mb) {
                store.push_internal_alert(note);
            }
        }
        // 低频日志也要及时落盘，否则进程被强制结束时会丢最后几十行。
        let weak_store = Arc::downgrade(&store);
        thread::spawn(move || {
            while let Some(store) = weak_store.upgrade() {
                store.flush_writer();
                drop(store);
                thread::sleep(Duration::from_secs(1));
            }
        });

        let d1 = daemon.clone();
        thread::spawn(move || pump_jlink_events(d1, jlink_rx));
        let d2 = daemon.clone();
        thread::spawn(move || pump_stream_events(d2, stream_rx));

        Ok(daemon)
    }

    pub fn use_probe_rs_active(&self) -> bool {
        *self.active_backend.lock().unwrap() == "probe_rs"
    }

    pub fn active_probe_status(&self) -> JLinkStatus {
        if self.use_probe_rs_active() {
            self.probe_rs.status()
        } else {
            self.jlink.status()
        }
    }

    fn select_effective_backend(
        &self,
        backend_ov: Option<&str>,
        selector_ov: Option<&str>,
        custom_jlink_dir: Option<&str>,
        esp: bool,
    ) -> &'static str {
        let cfg = self.config.lock().unwrap().clone();
        let wanted = backend_ov.unwrap_or(&cfg.probe_backend);
        let selector = selector_ov.or(cfg.probe_serial.as_deref());
        let env = discover_environment(custom_jlink_dir.or(cfg.jlink_dir.as_deref()), cfg.uv4_path.as_deref());
        let dll_probes = self
            .jlink
            .list_probes(custom_jlink_dir.map(str::to_owned).or(cfg.jlink_dir.clone()))
            .unwrap_or_default();
        let prs_probes = list_probe_rs_probes(&env.usb_probes);
        choose_probe_backend(wanted, selector, env.jlink.found, &dll_probes, &prs_probes, esp)
    }

    fn save_settings(&self, update: impl FnOnce(&mut AppConfig)) -> io::Result<(PathBuf, AppConfig)> {
        let mut cfg = self.config.lock().unwrap();
        let mut next = cfg.clone();
        update(&mut next);
        let clean = next.normalized();
        let path = save_config(&clean, Some(&self.config_path))?;
        *cfg = clean.clone();
        drop(cfg);
        // 链路可能属于另一个设备，分帧方式以它自己的设置为准。
        let rtt_raw = self.link_config(Link::Probe).rtt_framing == "raw";
        let uart_raw = self.link_config(Link::Uart).uart_framing == "raw";
        self.rtt_raw_framing.store(rtt_raw, Ordering::Relaxed);
        self.telnet.set_raw_mode(rtt_raw);
        self.uart.set_raw_mode(uart_raw);
        Ok((path, clean))
    }

    /// 界面整份提交配置。`last_build` 由守护进程维护，不接受客户端可能过期的副本。
    fn replace_settings(&self, cfg: AppConfig) -> Result<(PathBuf, AppConfig), String> {
        if let Some(p) = cfg.boot_banner_regex.as_deref() {
            Regex::new(p.trim()).map_err(|e| format!("启动横幅正则无效：{e}"))?;
        }
        {
            let current = self.config.lock().unwrap();
            let wanted = cfg.active_device.as_deref();
            let same = match (wanted, current.active_device.as_deref()) {
                (Some(a), Some(b)) => same_name(a, b),
                (a, b) => a.is_none() && b.is_none(),
            };
            if !same {
                // 界面还停在旧设备上（例如 AI 刚切换过），此时保存会把两个设备的设置混在一起。
                return Err(format!(
                    "当前设备已切换为「{}」，界面内容尚未更新，请稍后重试",
                    current.active_device.as_deref().unwrap_or("未命名")
                ));
            }
        }
        let (path, clean) = self
            .save_settings(|current| {
                let last_build = current.last_build.take();
                let devices = std::mem::take(&mut current.devices);
                let active = current.active_device.take();
                *current = cfg;
                current.last_build = last_build;
                current.devices = devices;
                current.active_device = active;
            })
            .map_err(|e| format!("保存配置失败：{e}"))?;
        self.store.set_boot_banner(clean.boot_banner_regex.as_deref())?;
        if clean.recordings_max_mb > 0 {
            if let Some(note) = self.store.enforce_recordings_limit(clean.recordings_max_mb) {
                self.store.push_internal_alert(note);
            }
        }
        Ok((path, clean))
    }

    /// 编译与烧录互斥：并发执行会读到写了一半的固件。
    fn lock_job(&self) -> Result<std::sync::MutexGuard<'_, ()>, String> {
        match self.build_mutex.try_lock() {
            Ok(g) => Ok(g),
            Err(std::sync::TryLockError::Poisoned(e)) => Ok(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                let what = progress::current().map_or_else(
                    || "编译或烧录".to_owned(),
                    |j| format!("{}（{}）", if j.kind == "flash" { "烧录" } else { "编译" }, j.stage),
                );
                Err(format!("正在{what}，请等待完成后再试"))
            }
        }
    }

    fn remember_connection_config(&self, mut cfg: AppConfig) {
        let mut current = self.config.lock().unwrap();
        let device = cfg.active_device.clone();
        let saved = current.view(device.as_deref());
        // 连接请求里的 RTT 地址只对本次有效：重新编译后它就会过期。手填地址由保存配置写入。
        cfg.rtt_address = saved.rtt_address;
        cfg.last_build = saved.last_build;
        // 连接要等几秒，期间用户可能已切到别的设备。
        current.store_for(device.as_deref(), &cfg);
        let _ = save_config(&current, Some(&self.config_path));
    }

    /// 某条链路所属设备的设置。链路空闲时为当前设备的设置。
    fn link_config(&self, link: Link) -> AppConfig {
        let owner = self.store.link_device(link);
        self.config.lock().unwrap().view(owner.as_deref())
    }

    fn held_by_other(&self, link: Link, cfg: &AppConfig) -> Option<String> {
        self.store
            .link_device(link)
            .filter(|owner| !cfg.is_active(owner))
    }

    /// 让链路归 `cfg` 所属的设备使用。原来属于别的设备时先断开，避免两者的日志混在一起。
    fn claim_link(&self, link: Link, cfg: &AppConfig) {
        if let Some(other) = self.held_by_other(link, cfg) {
            self.release_link(link);
            if let Some(name) = &cfg.active_device {
                self.store.push(
                    "SYS".into(),
                    None,
                    None,
                    format!("{}已从「{other}」切换到「{name}」", link.label()),
                    false,
                );
            }
        }
        self.store.set_link_device(link, cfg.active_device.clone());
    }

    fn release_link(&self, link: Link) {
        match link {
            Link::Probe => {
                let _ = self.jlink.disconnect();
                let _ = self.probe_rs.disconnect();
                self.telnet.stop();
            }
            Link::Uart => self.uart.stop(),
        }
        // 断开前收到的最后几行还在分帧器里，等它们按原设备入库。
        if self.store.link_device(link).is_some() {
            thread::sleep(Duration::from_millis(IDLE_FLUSH_MS + 60));
            self.store.set_link_device(link, None);
        }
    }

    pub fn devices_json(&self) -> Value {
        let cfg = self.config.lock().unwrap().clone();
        let (probe, uart) = (self.store.link_device(Link::Probe), self.store.link_device(Link::Uart));
        let holds = |owner: &Option<String>, name: &str| owner.as_deref().is_some_and(|o| same_name(o, name));
        let list: Vec<Value> = cfg
            .devices
            .iter()
            .map(|d| {
                let v = cfg.view(Some(&d.name));
                json!({
                    "name": d.name,
                    "active": cfg.is_active(&d.name),
                    "device": v.device,
                    "project_path": v.project_path,
                    "uart_port": v.uart_port,
                    "family": capability::family(v.device.as_deref(), uses_esp_idf(&v)),
                    "esp_idf": uses_esp_idf(&v),
                    "holds_probe": holds(&probe, &d.name),
                    "holds_uart": holds(&uart, &d.name),
                })
            })
            .collect();
        json!(list)
    }

    pub fn manage_devices(&self, req: DeviceRequest) -> Result<Value, String> {
        let action = req.action.trim().to_ascii_lowercase();
        if !matches!(action.as_str(), "" | "list") {
            // 编译和烧录会把结果写进当前设备，进行中不能切走。
            let _lock = self.lock_job()?;
            let need_new = || req.new_name.clone().ok_or_else(|| "缺少 new_name".to_owned());
            let mut next = self.config.lock().unwrap().clone();
            match action.as_str() {
                "add" => next.add_device(&req.name, req.current_name.as_deref())?,
                "switch" => next.switch_device(&req.name)?,
                "rename" => {
                    let new = next.rename_device(&req.name, &need_new()?)?;
                    for link in [Link::Probe, Link::Uart] {
                        if self.store.link_device(link).is_some_and(|d| same_name(&d, &req.name)) {
                            self.store.set_link_device(link, Some(new.clone()));
                        }
                    }
                }
                "remove" => {
                    next.remove_device(&req.name)?;
                    for link in [Link::Probe, Link::Uart] {
                        if self.store.link_device(link).is_some_and(|d| same_name(&d, &req.name)) {
                            self.release_link(link);
                        }
                    }
                }
                other => return Err(format!("不支持的操作 `{other}`（list / add / switch / rename / remove）")),
            }
            // 第一次启用多设备：已经建立的连接属于原来那套设置。
            if action == "add" && next.devices.len() == 2 {
                let original = next.devices[0].name.clone();
                if self.active_probe_status().connected || self.telnet.status().active {
                    self.store.set_link_device(Link::Probe, Some(original.clone()));
                }
                if self.uart.status().active {
                    self.store.set_link_device(Link::Uart, Some(original));
                }
            }
            self.save_settings(|cfg| *cfg = next).map_err(|e| format!("保存配置失败：{e}"))?;
        }
        Ok(json!({
            "ok": true,
            "active_device": self.config.lock().unwrap().active_device.clone(),
            "devices": self.devices_json(),
        }))
    }

    /// ESP32 没有占用探针时，复位走串口的 RTS 线。
    fn resets_over_uart(&self, name: Option<&str>) -> bool {
        let cfg = self.config.lock().unwrap().view(name);
        is_esp32(&cfg)
            && match name {
                Some(n) => !self.store.link_device(Link::Probe).is_some_and(|o| same_name(&o, n)),
                None => !self.active_probe_status().connected,
            }
    }

    /// 调试器当前连着的正是这个设备的乐鑫芯片。
    fn esp_probe_open(&self, cfg: &AppConfig) -> bool {
        let s = self.active_probe_status();
        s.connected
            && self.held_by_other(Link::Probe, cfg).is_none()
            && s.device.as_deref().and_then(espidf::idf_target_name).is_some()
    }

    /// 请求里带 `device_name` 时：编译、烧录、连接先切换到该设备；
    /// 直接操作硬件的请求则核对链路确实属于它，防止误操作另一块芯片。
    fn route_to_device(&self, path: &str, body: &[u8]) -> Result<(), String> {
        let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let Some(name) = v["device_name"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        {
            let mut probe = self.config.lock().unwrap().clone();
            probe.switch_device(name)?;
        }
        let link = match path {
            "/api/connect" | "/api/jlink/connect" | "/api/uart/connect" | "/api/build" | "/api/flash"
            | "/api/project/inspect" | "/api/framing" => {
                if !self.config.lock().unwrap().is_active(name) {
                    self.manage_devices(DeviceRequest {
                        action: "switch".into(),
                        name: name.to_owned(),
                        ..Default::default()
                    })?;
                }
                return Ok(());
            }
            "/api/send" if matches!(v["target"].as_str(), Some("uart" | "com")) => Link::Uart,
            "/api/uart/lines" => Link::Uart,
            "/api/target/reset" if v["mode"].as_str() == Some("uart_rts") || self.resets_over_uart(Some(name)) => Link::Uart,
            "/api/send" | "/api/swo" | "/api/symbols" => Link::Probe,
            p if ["/api/target/", "/api/mem/", "/api/var/", "/api/svd/", "/api/debug/"]
                .iter()
                .any(|x| p.starts_with(x)) =>
            {
                Link::Probe
            }
            _ => return Ok(()),
        };
        match self.store.link_device(link) {
            Some(owner) if same_name(&owner, name) => Ok(()),
            Some(owner) => Err(format!(
                "{}当前连接的是「{owner}」，不是「{name}」。请先连接「{name}」再操作",
                link.label()
            )),
            None => Err(format!("「{name}」还没有连接{}", link.label())),
        }
    }

    /// 一颗芯片的现场信息。`deep` 时额外查找 ELF、SVD 和 probe-rs 目标库，较慢，只用于生成清单。
    /// `name` 是 `cfg` 所属的设备；单设备时为 None。
    fn with_facts<T>(
        &self,
        name: Option<&str>,
        cfg: &AppConfig,
        deep: bool,
        f: impl FnOnce(&capability::Facts<'_>) -> T,
    ) -> T {
        let holds = |link: Link| match (self.store.link_device(link), name) {
            (Some(owner), Some(name)) => same_name(&owner, name),
            (None, Some(_)) => false,
            _ => true,
        };
        let probe_connected = self.active_probe_status().connected && holds(Link::Probe);
        let esp = is_esp32(cfg);
        let backend = if probe_connected {
            self.active_backend.lock().unwrap().clone()
        } else if matches!(cfg.probe_backend.as_str(), "jlink_dll" | "probe_rs") {
            cfg.probe_backend.clone()
        } else if esp {
            "probe_rs".into()
        } else if deep && !list_usb_probes().is_empty() {
            self.select_effective_backend(Some(&cfg.probe_backend), cfg.probe_serial.as_deref(), None, false).to_owned()
        } else {
            String::new()
        };
        let device = cfg.device.as_deref().filter(|d| !d.trim().is_empty());
        let target = esp_target(cfg);
        f(&capability::Facts {
            device,
            backend: &backend,
            esp_idf: uses_esp_idf(cfg),
            esp_target: target.as_deref(),
            probe_connected,
            uart_connected: self.uart.status().active && holds(Link::Uart),
            uart_port: cfg.uart_port.as_deref().filter(|p| !p.trim().is_empty()),
            has_elf: deep && self.resolve_active_elf_path(cfg).is_some_and(|p| p.is_file()),
            has_svd: (deep && device.is_some()).then(|| {
                svd::discover_svd_file(
                    cfg.svd_path.as_deref(),
                    None,
                    cfg.uv4_path.as_deref(),
                    cfg.jlink_dir.as_deref(),
                    device,
                )
                .is_some()
            }),
            probe_rs_target: device.filter(|_| deep && !esp).and_then(probe::has_builtin_target),
            no_auto_halt: cfg.no_auto_halt,
            multi_device: cfg.devices.len() > 1,
        })
    }

    /// 各设备能用什么、不能用什么，以及达到常见目的的推荐做法。
    pub fn capabilities(&self, name: Option<&str>) -> Result<Value, String> {
        let cfg = self.config.lock().unwrap().clone();
        let describe = |v: &AppConfig, name: Option<&str>| {
            let mut out = self.with_facts(name, v, true, capability::summary);
            if let Some(n) = name {
                out["name"] = json!(n);
                out["active"] = json!(cfg.is_active(n));
            }
            out
        };
        let name = name.map(str::trim).filter(|s| !s.is_empty());
        if cfg.devices.is_empty() {
            if let Some(n) = name {
                return Err(format!("没有名为「{n}」的设备：还没有启用多设备，请省略 device_name"));
            }
            return Ok(json!({ "devices": [describe(&cfg, None)] }));
        }
        if let Some(n) = name {
            cfg.clone().switch_device(n)?;
        }
        let list: Vec<Value> = cfg
            .devices
            .iter()
            .filter(|d| name.is_none_or(|n| same_name(&d.name, n)))
            .map(|d| describe(&cfg.view(Some(&d.name)), Some(&d.name)))
            .collect();
        Ok(json!({ "devices": list }))
    }

    /// 芯片本身做不到的操作在这里拦下，并告诉调用者改用什么办法。
    fn refuse_unsupported(&self, path: &str, body: &[u8]) -> Option<String> {
        let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let (name, cfg) = {
            let cfg = self.config.lock().unwrap();
            let named = v["device_name"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
            let target = named.or_else(|| self.store.link_device(Link::Probe)).or_else(|| cfg.active_device.clone());
            let view = cfg.view(target.as_deref());
            (target, view)
        };
        self.with_facts(name.as_deref(), &cfg, false, |f| {
            capability::refuse(f, path, v["mode"].as_str())
        })
    }

    pub fn set_framing(
        &self,
        rtt_framing: Option<&str>,
        uart_framing: Option<&str>,
    ) -> io::Result<Value> {
        let (_, clean) = self.save_settings(|cfg| {
            if let Some(rf) = rtt_framing {
                cfg.rtt_framing = rf.to_owned();
            }
            if let Some(uf) = uart_framing {
                cfg.uart_framing = uf.to_owned();
            }
        })?;
        Ok(json!({
            "ok": true,
            "rtt_framing": clean.rtt_framing,
            "uart_framing": clean.uart_framing,
        }))
    }

    fn update_probe_symbolizer(&self, cfg: &AppConfig) {
        let sym = self
            .resolve_active_elf_path(cfg)
            .and_then(|p| ElfSymbolizer::load(&p).ok());
        self.probe_rs.set_elf_symbolizer(sym);
    }

    pub fn target_read_mem(&self, addr: u32, len: usize, width: u32) -> Result<Vec<u8>, String> {
        if self.use_probe_rs_active() {
            self.probe_rs.read_mem(addr, len, width)
        } else {
            self.jlink.read_mem(addr, len, width)
        }
    }

    pub fn target_write_mem(&self, addr: u32, data: Vec<u8>, width: u32) -> Result<usize, String> {
        if self.use_probe_rs_active() {
            self.probe_rs.write_mem(addr, &data, width)
        } else {
            self.jlink.write_mem(addr, data, width)
        }
    }

    pub fn target_reset(&self, halt: bool, reset_mode: Option<&str>) -> Result<(), String> {
        let before = self.store.epoch();
        self.store.mark_action();
        if self.use_probe_rs_active() {
            self.probe_rs.reset(halt, reset_mode)?;
        } else {
            self.jlink.reset(halt, reset_mode)?;
        }
        self.store.wait_epoch_after(before, EPOCH_SETTLE);
        Ok(())
    }

    /// 通过串口 RTS 拉低复位脚。芯片启动日志会立刻到来，因此先切分 Epoch 再动作。
    pub fn uart_rts_reset(&self, ms: u64) -> Result<(), String> {
        if self.uart.status().active {
            self.store
                .push_link_event(Link::Uart, "=== TARGET RESET (UART RTS) ===".into(), true);
        }
        self.uart.pulse_reset(ms)
    }

    pub fn target_halt(&self) -> Result<(), String> {
        if self.use_probe_rs_active() {
            self.probe_rs.halt()
        } else {
            self.jlink.halt()
        }
    }

    fn list_breakpoints(&self) -> Result<Vec<jlink::BreakpointInfo>, String> {
        if self.use_probe_rs_active() {
            self.probe_rs.list_breakpoints()
        } else {
            self.jlink.list_breakpoints()
        }
    }

    pub fn target_go(&self) -> Result<(), String> {
        if self.use_probe_rs_active() {
            self.probe_rs.run()
        } else {
            self.jlink.go()
        }
    }

    fn apply_connect_request(&self, req: ConnectRequest) -> AppConfig {
        let mut cfg = self.config.lock().unwrap().clone();
        if let Some(m) = req.rtt_mode {
            cfg.rtt_mode = m;
        }
        if let Some(pb) = req.probe_backend {
            cfg.probe_backend = pb;
        }
        if let Some(rf) = req.rtt_framing {
            cfg.rtt_framing = rf;
        }
        if let Some(uf) = req.uart_framing {
            cfg.uart_framing = uf;
        }
        if let Some(d) = req.jlink_dir {
            cfg.jlink_dir = (!d.trim().is_empty()).then_some(d);
        }
        if let Some(pid) = req.probe_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            cfg.probe_serial = Some(pid.strip_prefix("jlink:").unwrap_or(pid).to_owned());
        } else if let Some(sn) = req.serial_number {
            cfg.probe_serial = (sn > 0).then(|| sn.to_string());
        }
        if let Some(dev) = req.device {
            cfg.device = (!dev.trim().is_empty()).then_some(dev.trim().to_owned());
        }
        if let Some(iface) = req.interface {
            cfg.interface = iface;
        }
        if let Some(spd) = req.speed_khz {
            cfg.speed_khz = spd;
        }
        if let Some(addr) = req.rtt_address {
            cfg.rtt_address = (!addr.trim().is_empty()).then_some(addr.trim().to_owned());
        }
        if let Some(p) = req.rtt_telnet_port {
            cfg.rtt_telnet_port = p;
        }
        if let Some(port) = req.uart_port {
            let trimmed = port.trim();
            cfg.uart_port = (!trimmed.is_empty()).then_some(trimmed.to_ascii_uppercase());
        }
        if let Some(b) = req.uart_baud {
            cfg.uart_baud = b;
        }
        if let Some(db) = req.uart_data_bits {
            cfg.uart_data_bits = db;
        }
        if let Some(par) = req.uart_parity {
            cfg.uart_parity = par;
        }
        if let Some(sb) = req.uart_stop_bits {
            cfg.uart_stop_bits = sb;
        }
        if let Some(dtr) = req.uart_dtr {
            cfg.uart_dtr = dtr;
        }
        if let Some(rts) = req.uart_rts {
            cfg.uart_rts = rts;
        }
        if let Some(fc) = req.uart_flow_control {
            cfg.uart_flow_control = fc;
        }
        cfg.normalized()
    }

    fn activate_probe_transport(&self, cfg: &AppConfig, rtt_addr: Option<u32>) -> Result<(), String> {
        let wants_telnet = cfg.rtt_mode.eq_ignore_ascii_case("telnet") && cfg.rtt_telnet_port > 0;
        let _ = self.jlink.disconnect();
        let _ = self.probe_rs.disconnect();
        self.telnet.stop();
        self.claim_link(Link::Probe, cfg);
        let res = self.open_probe_transport(cfg, rtt_addr, wants_telnet);
        if res.is_err() {
            self.store.set_link_device(Link::Probe, None);
        }
        res
    }

    fn open_probe_transport(
        &self,
        cfg: &AppConfig,
        rtt_addr: Option<u32>,
        wants_telnet: bool,
    ) -> Result<(), String> {
        self.rtt_raw_framing
            .store(cfg.rtt_framing == "raw", Ordering::Relaxed);

        if wants_telnet {
            self.telnet
                .start(cfg.rtt_telnet_port, cfg.rtt_framing == "raw")?;
            *self.rtt_mode.lock().unwrap() = "telnet".into();
            return Ok(());
        }

        let selector = cfg.probe_serial.clone();
        let backend = self.select_effective_backend(
            Some(&cfg.probe_backend),
            selector.as_deref(),
            cfg.jlink_dir.as_deref(),
            is_esp32(cfg),
        );
        // 乐鑫芯片以工程选定的型号为准，没填型号也能连。
        let dev = match esp_target(cfg).filter(|_| backend == "probe_rs") {
            Some(t) => t,
            None => cfg
                .device
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "请填写目标芯片型号（如 STM32F407ZGT6）".to_owned())?
                .to_owned(),
        };
        let serial_number = selector.as_deref().and_then(|s| s.trim().parse::<u32>().ok());
        let conn = JLinkConnectParams {
            jlink_dir: cfg.jlink_dir.clone(),
            serial_number,
            device: dev,
            interface: cfg.interface.clone(),
            speed_khz: cfg.speed_khz,
            rtt_address: rtt_addr,
        };
        if backend == "probe_rs" {
            self.update_probe_symbolizer(cfg);
            self.probe_rs.connect(conn, selector)?;
            *self.active_backend.lock().unwrap() = "probe_rs".into();
        } else {
            self.jlink.connect(conn)?;
            *self.active_backend.lock().unwrap() = "jlink_dll".into();
        }
        *self.rtt_mode.lock().unwrap() = "direct".into();
        Ok(())
    }

    fn activate_uart_transport(&self, port: String, cfg: &AppConfig) -> Result<(), String> {
        self.uart.stop();
        self.claim_link(Link::Uart, cfg);
        // ESP32 的 DTR/RTS 接在 GPIO0/EN 上：DTR 有效时复位会进入下载模式而不运行程序。
        let esp = is_esp32(cfg);
        self.uart.start(UartConfig {
            port,
            baud: cfg.uart_baud,
            data_bits: cfg.uart_data_bits,
            parity: cfg.uart_parity.clone(),
            stop_bits: cfg.uart_stop_bits,
            dtr: cfg.uart_dtr && !esp,
            rts: cfg.uart_rts && !esp,
            flow_control: cfg.uart_flow_control.clone(),
            raw_mode: cfg.uart_framing == "raw",
        })
    }

    pub fn connect_jlink(&self, req: ConnectRequest) -> Result<Value, String> {
        let mut cfg = self.apply_connect_request(req);
        if cfg.rtt_mode.eq_ignore_ascii_case("off") {
            cfg.rtt_mode = "direct".into();
        }
        let rtt_addr = if !cfg.rtt_mode.eq_ignore_ascii_case("telnet") {
            match cfg.rtt_address.as_deref() {
                Some(raw) => Some(parse_hex_addr(raw)?),
                None => self.resolve_active_rtt_addr(&cfg),
            }
        } else {
            None
        };
        self.stop_demo();
        self.store.mark_action();
        self.activate_probe_transport(&cfg, rtt_addr)?;
        self.remember_connection_config(cfg);
        self.store.set_label("硬件采集");
        Ok(self.status_json_with_refresh(false))
    }

    pub fn disconnect_jlink(&self) -> Value {
        self.release_link(Link::Probe);
        self.status_json_with_refresh(false)
    }

    pub fn connect_uart(&self, req: ConnectRequest) -> Result<Value, String> {
        let mut cfg = self.apply_connect_request(req);
        // 多设备时不猜串口：猜错会抢走另一个设备的日志。
        if cfg.devices.is_empty() && cfg.uart_port.as_deref().is_none_or(|s| s.trim().is_empty()) {
            let ports = list_serial_ports();
            if let Some(first_usb) = ports
                .iter()
                .find(|p| p.port != "COM1")
                .or_else(|| ports.first())
            {
                cfg.uart_port = Some(first_usb.port.clone());
            }
        }
        let port_raw = cfg
            .uart_port
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "没有可用串口，请先为这个设备选择 COM 口".to_owned())?;
        let port = validate_com_name(port_raw)?;
        self.stop_demo();
        self.store.mark_action();
        let res = self.activate_uart_transport(port, &cfg);
        self.remember_connection_config(cfg);
        res?;
        self.store.set_label("硬件采集");
        Ok(self.status_json_with_refresh(false))
    }

    pub fn disconnect_uart(&self) -> Value {
        self.release_link(Link::Uart);
        self.status_json_with_refresh(false)
    }

    pub fn connect(&self, req: ConnectRequest) -> Result<Value, String> {
        let attach = req.attach_debugger;
        let mut cfg = self.apply_connect_request(req);
        let esp_debug = attach == Some(true) && is_esp32(&cfg);
        if esp_debug {
            cfg.rtt_mode = "direct".into();
        }

        // ESP-IDF 设备用串口看日志；一键连接不能顺手把探针从 STM32 上抢走，
        // 而且接上调试器会关掉看门狗、改变崩溃时的行为，只在用户明确要调试时才连。
        let wants_direct_rtt = esp_debug
            || cfg.rtt_mode.eq_ignore_ascii_case("direct")
                && cfg.device.as_deref().is_some_and(|s| !s.trim().is_empty())
                && !is_esp32(&cfg);
        let wants_telnet = cfg.rtt_mode.eq_ignore_ascii_case("telnet") && cfg.rtt_telnet_port > 0;
        let wants_uart = cfg.uart_port.as_deref().is_some_and(|s| !s.trim().is_empty());

        if !wants_direct_rtt && !wants_telnet && !wants_uart {
            return Err("请至少配置调试器直连（芯片型号）、RTT Telnet 端口，或串口 COM 号。".into());
        }

        // Pre-validate user inputs BEFORE disconnecting working sessions.
        let validated_rtt_addr = if wants_direct_rtt {
            match cfg.rtt_address.as_deref() {
                Some(raw) => Some(parse_hex_addr(raw)?),
                None => self.resolve_active_rtt_addr(&cfg),
            }
        } else {
            None
        };
        let validated_uart_port = if wants_uart {
            Some(validate_com_name(cfg.uart_port.as_deref().unwrap_or_default())?)
        } else {
            None
        };

        self.stop_demo();
        self.store.mark_action();

        let mut ok_count = 0usize;
        let mut errs: Vec<String> = Vec::new();

        if wants_direct_rtt || wants_telnet {
            match self.activate_probe_transport(&cfg, validated_rtt_addr) {
                Ok(()) => ok_count += 1,
                Err(e) => errs.push(format!("{}: {e}", if esp_debug { "调试器" } else { "J-Link/RTT" })),
            }
        } else if self.held_by_other(Link::Probe, &cfg).is_none() && (attach == Some(false) || !self.esp_probe_open(&cfg)) {
            self.release_link(Link::Probe);
        }

        if let Some(port) = validated_uart_port {
            match self.activate_uart_transport(port, &cfg) {
                Ok(()) => ok_count += 1,
                Err(e) => errs.push(format!("串口: {e}")),
            }
        } else if self.held_by_other(Link::Uart, &cfg).is_none() {
            self.release_link(Link::Uart);
        }

        self.remember_connection_config(cfg);

        if ok_count == 0 {
            return Err(errs.join("；"));
        }

        self.store.set_label("硬件采集");
        let mut st = self.status_json_with_refresh(false);
        if !errs.is_empty() {
            st["partial_warning"] = json!(errs.join("；"));
        }
        Ok(st)
    }

    pub fn stop_demo(&self) {
        if let Some(flag) = self.demo_stop.lock().unwrap().take() {
            flag.store(true, Ordering::Relaxed);
        }
        *self.demo_active.lock().unwrap() = false;
    }

    pub fn disconnect_all(&self) {
        self.stop_demo();
        self.release_link(Link::Probe);
        self.release_link(Link::Uart);
    }

    /// 断开全部硬件，准备退出。正在编译或烧录时拒绝；成功后不再接受新任务。
    fn prepare_shutdown(&self) -> Result<(), String> {
        std::mem::forget(self.lock_job()?);
        self.disconnect_all();
        Ok(())
    }

    pub fn set_uart_lines(&self, dtr: Option<bool>, rts: Option<bool>) -> Result<Value, String> {
        let cur = self.uart.status();
        let next_dtr = dtr.unwrap_or(cur.dtr);
        let next_rts = rts.unwrap_or(cur.rts);
        self.uart.set_control_lines(next_dtr, next_rts)?;
        {
            let owner = self.store.link_device(Link::Uart);
            let mut current = self.config.lock().unwrap();
            let mut cfg = current.view(owner.as_deref());
            cfg.uart_dtr = next_dtr;
            cfg.uart_rts = next_rts;
            let device = cfg.active_device.clone();
            current.store_for(device.as_deref(), &cfg);
            let _ = save_config(&current, Some(&self.config_path));
        }
        Ok(json!({ "ok": true, "uart": self.uart.status() }))
    }

    /// 定位工程/目标自己的产物：优先用本工具最近一次编译的记录，其次解析工程文件。
    /// 目标名对不上时报错，不会悄悄换成第一个目标。
    fn project_artifacts(
        &self,
        cfg: &AppConfig,
        project: Option<&str>,
        target: Option<&str>,
    ) -> Result<Artifacts, String> {
        let custom_cmd = cfg.custom_build_cmd.as_deref();
        let project = project.map(str::trim).filter(|s| !s.is_empty());
        let target = target.map(str::trim).filter(|s| !s.is_empty());
        let mut failed_build_ms = None;

        if let Some(last) = cfg.last_build.as_ref() {
            let project_ok = match project {
                Some(p) => {
                    !last.project_path.is_empty() && same_project(p, &last.project_path, custom_cmd)
                }
                None => last.project_path.is_empty(),
            };
            if project_ok && target.is_none_or(|t| t.eq_ignore_ascii_case(&last.target_name)) {
                failed_build_ms = (!last.success).then_some(last.finished_ms);
                let firmware = existing(last.firmware_path.as_deref());
                if firmware.is_some() {
                    let elf = existing(last.elf_path.as_deref());
                    // 在 IDE 里重新编译过时 hex 可能已落后于 elf，此时烧录 elf。
                    let firmware = match (&firmware, &elf) {
                        (Some(f), Some(e)) if !keil::hex_is_current(f, e) => Some(e.clone()),
                        _ => firmware,
                    };
                    return Ok(Artifacts {
                        firmware,
                        elf,
                        map: existing(last.map_path.as_deref()),
                        failed_build_ms,
                        ..Default::default()
                    });
                }
            }
        }

        let Some(project) = project else {
            return Ok(Artifacts {
                failed_build_ms,
                ..Default::default()
            });
        };
        let info = inspect_project(Some(project), None, custom_cmd)?;
        let by_name = |n: &str| info.targets.iter().find(|t| t.name.eq_ignore_ascii_case(n));
        let found = match target {
            None => info.targets.first(),
            Some(t) => {
                let default_preset = info.presets.first().map(String::as_str);
                by_name(t).or_else(|| match t.split_once("::") {
                    // 只有默认 preset 的构建目录被解析过，其他 preset 需要先编译。
                    Some((preset, exec)) if default_preset == Some(preset) => by_name(exec),
                    None if default_preset == Some(t) && info.targets.len() == 1 => {
                        info.targets.first()
                    }
                    _ => None,
                })
            }
        };
        let Some(t) = found else {
            let names: Vec<&str> = info.targets.iter().map(|t| t.name.as_str()).collect();
            let wanted = target.unwrap_or_default();
            if info.presets.iter().any(|p| wanted.split("::").next() == Some(p)) {
                return Err(format!("尚未编译过 `{wanted}`，请先编译或显式传入 firmware_path"));
            }
            return Err(format!(
                "工程中没有名为 `{wanted}` 的目标，可用目标：{}",
                names.join(" / ")
            ));
        };
        let elf = existing(t.elf_path.as_deref());
        Ok(Artifacts {
            firmware: existing(t.hex_path.as_deref())
                .or_else(|| elf.clone())
                .or_else(|| existing(t.firmware_path.as_deref())),
            elf,
            map: existing(t.map_path.as_deref()),
            device: t.device.clone().filter(|d| !d.is_empty()),
            rtt_address: t.rtt_address.clone(),
            failed_build_ms,
        })
    }

    fn active_artifacts(&self, cfg: &AppConfig) -> Artifacts {
        self.project_artifacts(cfg, cfg.project_path.as_deref(), cfg.target_name.as_deref())
            .unwrap_or_default()
    }

    pub fn resolve_active_rtt_addr(&self, cfg: &AppConfig) -> Option<u32> {
        let art = self.active_artifacts(cfg);
        art.rtt_address
            .as_deref()
            .and_then(|a| parse_hex_addr(a).ok())
            .or_else(|| resolve_rtt_address(art.elf.as_deref(), art.map.as_deref()))
            .or_else(|| {
                let fw = existing(cfg.custom_firmware_path.as_deref())?;
                resolve_rtt_address(companion_elf(&fw).as_deref(), None)
            })
    }

    pub fn resolve_active_elf_path(&self, cfg: &AppConfig) -> Option<PathBuf> {
        self.active_artifacts(cfg)
            .elf
            .or_else(|| companion_elf(&existing(cfg.custom_firmware_path.as_deref())?))
    }

    pub fn send(&self, req: SendRequest) -> Result<Value, String> {
        let mut payload = if let Some(ref hex) = req.hex {
            parse_hex_bytes(hex)?
        } else {
            let mut bytes = req.text.unwrap_or_default().into_bytes();
            match req.line_ending.as_deref().unwrap_or("") {
                "lf" | "\\n" => bytes.push(b'\n'),
                "crlf" | "\\r\\n" => bytes.extend_from_slice(b"\r\n"),
                "cr" | "\\r" => bytes.push(b'\r'),
                _ => {}
            }
            bytes
        };

        let preview = if req.hex.is_some()
            || payload
                .iter()
                .any(|&b| b < 0x20 && !matches!(b, b'\r' | b'\n' | b'\t'))
        {
            input::format_raw_hex_lines(&payload).join(" / ")
        } else {
            String::from_utf8_lossy(&payload).trim_end().to_owned()
        };

        let target = req.target.trim().to_ascii_lowercase();
        // 设备可能在写入返回前就已应答，因此先记录起点。
        self.store.mark_action();
        let sent = match target.as_str() {
            "uart" | "com" => {
                let n = self.uart.write(payload.clone())?;
                self.store.push_with_direction(
                    "SYS".into(),
                    Some("tx".into()),
                    None,
                    Some("UART".into()),
                    format!("TX UART: {preview}"),
                    false,
                );
                n
            }
            "rtt" | "" => {
                let ch = req.channel.unwrap_or(0);
                let mode = self.rtt_mode.lock().unwrap().clone();
                let n = if mode == "telnet" && self.telnet.status().connected {
                    self.telnet.write(payload.clone())?
                } else if self.use_probe_rs_active() {
                    self.probe_rs.write_rtt(ch, payload.clone())?
                } else {
                    self.jlink.write_rtt(ch, payload.clone())?
                };
                self.store.push_with_direction(
                    "SYS".into(),
                    Some("tx".into()),
                    Some(ch),
                    Some(format!("RTT#{ch}")),
                    format!("TX RTT#{ch}: {preview}"),
                    false,
                );
                n
            }
            _ => return Err(format!("不支持的发送目标：{}（支持 rtt / uart）", req.target)),
        };

        payload.clear();
        Ok(json!({ "ok": true, "bytes_sent": sent }))
    }

    pub fn build(&self, req: BuildRequest) -> Result<Value, String> {
        let _build_lock = self.lock_job()?;
        let _job = progress::begin("build", "编译中");
        let cfg = self.config.lock().unwrap().clone();
        let proj = req.project_path.or(cfg.project_path.clone());
        let project_changed = match (proj.as_deref(), cfg.project_path.as_deref()) {
            (Some(a), Some(b)) => !same_project(a, b, cfg.custom_build_cmd.as_deref()),
            (Some(_), None) => true,
            _ => false,
        };
        // 旧工程的目标名对新工程没有意义。
        let target = req
            .target_name
            .or(cfg.target_name.clone().filter(|_| !project_changed));
        let uv4 = req.uv4_path.or(cfg.uv4_path.clone());
        let custom_cmd = req.custom_build_cmd.or(cfg.custom_build_cmd.clone());
        let toolchain = req
            .toolchain
            .clone()
            .or(cfg.toolchain.clone().filter(|_| !project_changed));
        let esp = toolchain.as_deref().is_none_or(|t| t != "custom")
            && proj.as_deref().is_some_and(espidf::is_project);
        let timeout = req.timeout_secs.unwrap_or(if esp { espidf::BUILD_TIMEOUT_SECS } else { 120 });

        self.store.push_device_event(
            cfg.active_device.clone(),
            format!(
                "开始编译工程 [{}]：{}",
                toolchain.as_deref().unwrap_or("auto"),
                proj.as_deref()
                    .or(custom_cmd.as_deref())
                    .unwrap_or("default")
            ),
            false,
        );
        let result = build_project(MultiBuildRequest {
            project_path: proj.as_deref(),
            toolchain: toolchain.as_deref(),
            target_name: target.as_deref(),
            rebuild: req.rebuild,
            timeout_secs: timeout,
            custom_uv4_path: uv4.as_deref(),
            custom_build_cmd: custom_cmd.as_deref(),
            custom_firmware_path: cfg.custom_firmware_path.as_deref(),
            device_hint: cfg.device.as_deref().filter(|_| !project_changed),
            custom_idf_path: cfg.idf_path.as_deref(),
        })
        .inspect_err(|e| {
            // 编译器没能启动也算编译失败，否则随后的烧录会把旧产物当成新固件。
            let mut next = self.config.lock().unwrap();
            let same = !project_changed && (target.is_none() || target == next.target_name);
            if let Some(last) = next.last_build.as_mut().filter(|_| same) {
                last.success = false;
                last.finished_ms = now_ms();
                let _ = save_config(&next, Some(&self.config_path));
            }
            self.store
                .push_device_event(cfg.active_device.clone(), format!("编译未能执行：{e}"), false);
        })?;

        {
            let mut next = self.config.lock().unwrap();
            let target_changed = next.target_name.as_deref() != Some(result.target_name.as_str());
            if project_changed {
                // 手填项都是针对旧工程的，带到新工程会连错地址、用错固件和寄存器描述。
                next.rtt_address = None;
                next.svd_path = None;
                if result.toolchain != "custom" {
                    next.custom_firmware_path = None;
                }
            }
            if proj.is_some() {
                next.project_path = Some(result.project_path.clone());
            }
            next.target_name = Some(result.target_name.clone());
            if !result.device.is_empty()
                && (project_changed || target_changed || next.device.is_none())
            {
                next.device = Some(result.device.clone());
            }
            let recorded_project = if proj.is_some() {
                result.project_path.clone()
            } else {
                String::new()
            };
            let previous = next.last_build.take().filter(|b| {
                b.project_path == recorded_project && b.target_name == result.target_name
            });
            next.last_build = Some(if result.success {
                LastBuild {
                    project_path: recorded_project,
                    target_name: result.target_name.clone(),
                    success: true,
                    firmware_path: result.firmware_path.clone(),
                    elf_path: result.axf_path.clone(),
                    map_path: result.map_path.clone(),
                    finished_ms: now_ms(),
                }
            } else {
                // 保留上次成功的产物供符号解析（芯片里运行的仍是它），但标记为失败以阻止误烧。
                LastBuild {
                    project_path: recorded_project,
                    target_name: result.target_name.clone(),
                    success: false,
                    finished_ms: now_ms(),
                    ..previous.unwrap_or_default()
                }
            });
            let _ = save_config(&next, Some(&self.config_path));
        }

        let summary = if result.success {
            format!(
                "编译成功 [{} / {}] · {} ms · 0 错误 / {} 警告",
                result.toolchain, result.target_name, result.duration_ms, result.warnings
            )
        } else {
            format!(
                "编译失败 [{} / {}] · {} 错误 / {} 警告",
                result.toolchain, result.target_name, result.errors, result.warnings
            )
        };
        self.store.push_device_event(cfg.active_device.clone(), summary, false);
        if let Some(note) = result.artifact_note.as_deref() {
            self.store
                .push_device_event(cfg.active_device.clone(), format!("⚠ {note}"), false);
        }

        let mut out = serde_json::to_value(&result).map_err(|e| e.to_string())?;
        let footprint = if result.toolchain == "esp_idf" {
            espidf::footprint(Path::new(&result.project_path)).filter(|_| result.success)
        } else {
            compute_footprint(
                result.axf_path.as_deref().map(Path::new),
                result.map_path.as_deref().map(Path::new),
                result.flash_limit_bytes,
                result.ram_limit_bytes,
            )
        };
        if let Some(mut fp) = footprint {
            let mut prev = self.prev_footprint.lock().unwrap();
            let key = format!("{}|{}", result.project_path, result.target_name);
            if let Some((_, old)) = prev.as_ref().filter(|(k, _)| *k == key) {
                fp.flash_delta_bytes =
                    Some(fp.flash_used_bytes as i64 - old.flash_used_bytes as i64);
                fp.ram_delta_bytes = Some(fp.ram_used_bytes as i64 - old.ram_used_bytes as i64);
            }
            *prev = Some((key, fp.clone()));
            out["footprint"] = serde_json::to_value(&fp).unwrap_or(Value::Null);
        }
        Ok(out)
    }

    pub fn flash(&self, req: FlashRequest) -> Result<Value, String> {
        let _job_lock = self.lock_job()?;
        let _job = progress::begin("flash", "准备固件");
        let cfg = self.config.lock().unwrap().clone();
        let custom_cmd = cfg.custom_build_cmd.as_deref();
        let same_as_configured = match (req.project_path.as_deref(), cfg.project_path.as_deref()) {
            (Some(a), Some(b)) => same_project(a, b, custom_cmd),
            (Some(_), None) => false,
            (None, _) => true,
        };
        let project = req.project_path.clone().or(cfg.project_path.clone());
        let target = req
            .target_name
            .clone()
            .or(cfg.target_name.clone().filter(|_| same_as_configured));
        let same_target = same_as_configured && target == cfg.target_name;

        let custom_mode = cfg.toolchain.as_deref() == Some("custom");
        if let Some(p) = project.as_deref().filter(|p| !custom_mode && espidf::is_project(p)) {
            let fw = req.firmware_path.as_deref().map(str::trim).filter(|s| !s.is_empty());
            return self.flash_esp32(&cfg, p, fw, &req);
        }
        if req.app_only {
            return Err("“仅烧录程序”只适用于 ESP-IDF 工程".into());
        }
        if same_as_configured && cfg.device.as_deref().and_then(espidf::idf_target_name).is_some() {
            return Err("ESP32 请打开 ESP-IDF 工程后烧录：需要一并写入引导程序和分区表，不能只烧单个固件文件".into());
        }

        let artifacts = self.project_artifacts(&cfg, project.as_deref(), target.as_deref());
        let explicit = req
            .firmware_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);

        let (firmware, elf_path, map_path, proj_device) = if let Some(fw) = explicit {
            // 指定了固件时，工程信息只在它确实是该工程的产物时才采用。
            let art = artifacts.unwrap_or_default();
            let belongs = art.firmware.as_deref() == Some(fw.as_path())
                || art.elf.as_deref() == Some(fw.as_path());
            let elf = if belongs { art.elf } else { companion_elf(&fw) };
            (fw, elf, art.map.filter(|_| belongs), art.device)
        } else {
            let art = artifacts?;
            let manual = existing(cfg.custom_firmware_path.as_deref()).filter(|_| same_as_configured);
            let (fw, elf, map) = match (art.firmware, manual) {
                (Some(fw), _) => {
                    let elf = art.elf.or_else(|| companion_elf(&fw));
                    (fw, elf, art.map)
                }
                (None, Some(fw)) => {
                    let elf = companion_elf(&fw);
                    (fw, elf, None)
                }
                (None, None) => {
                    return Err(
                        "没有找到当前工程的固件，请先编译，或传入固件路径（.hex / .axf / .elf / .bin）"
                            .into(),
                    )
                }
            };
            if let Some(failed_ms) = art.failed_build_ms {
                let built_ms = fs::metadata(&fw)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_millis() as u64);
                if built_ms <= failed_ms {
                    return Err(format!(
                        "最近一次编译失败，{} 是修改前的旧固件，已拒绝烧录。请先修复编译错误；确实要烧旧固件请显式传入 firmware_path",
                        fw.display()
                    ));
                }
            }
            (fw, elf, map, art.device)
        };
        let elf_path = req.elf_path.map(PathBuf::from).or(elf_path);
        let map_path = req.map_path.map(PathBuf::from).or(map_path);

        let configured_device = cfg.device.clone().filter(|s| !s.trim().is_empty());
        let device = req
            .device
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                if same_target {
                    configured_device.or(proj_device)
                } else {
                    // 换了工程/目标：以它自己声明的芯片为准，而不是上一个工程的。
                    let declared = proj_device.or_else(|| {
                        let info = inspect_project(project.as_deref(), None, custom_cmd).ok()?;
                        let name = target.as_deref();
                        info.targets
                            .into_iter()
                            .find(|t| name.is_none_or(|n| t.name.eq_ignore_ascii_case(n)))?
                            .device
                            .filter(|d| !d.is_empty())
                    });
                    declared.or(configured_device)
                }
            })
            .ok_or_else(|| "请指定 MCU 芯片型号（如 STM32F407ZG）".to_owned())?;

        let base_addr = match req.base_addr.as_deref() {
            Some(s) if !s.trim().is_empty() => parse_hex_addr(s)?,
            _ => 0x0800_0000,
        };
        let explicit_rtt = match req.rtt_address.as_deref() {
            Some(s) if !s.trim().is_empty() => Some(parse_hex_addr(s)?),
            // 固件自带的符号最准确；解析不到时才用手填地址，仍没有则由后端扫描 RAM。
            _ if resolve_rtt_address(elf_path.as_deref(), map_path.as_deref()).is_none()
                && same_as_configured =>
            {
                cfg.rtt_address.as_deref().and_then(|a| parse_hex_addr(a).ok())
            }
            _ => None,
        };
        let selector = req
            .probe_id
            .filter(|s| !s.trim().is_empty())
            .or_else(|| req.serial_number.filter(|n| *n > 0).map(|n| n.to_string()))
            .or_else(|| cfg.probe_serial.clone())
            .map(|s| s.trim().strip_prefix("jlink:").unwrap_or(s.trim()).to_owned());
        let serial_number = selector.as_deref().and_then(|s| s.parse::<u32>().ok());

        let backend = self.select_effective_backend(
            req.probe_backend.as_deref(),
            selector.as_deref(),
            req.jlink_dir.as_deref(),
            false,
        );
        if backend == "probe_rs" {
            if let Some(why) = probe::flash_refusal(&device) {
                return Err(why);
            }
        }
        let flash_params = FlashParams {
            firmware_path: firmware,
            base_addr,
            elf_path: elf_path.clone(),
            map_path,
            explicit_rtt_addr: explicit_rtt,
            force: req.force,
            unlock_protection: req.unlock_protection.unwrap_or(cfg.auto_unlock_protection),
            lock_after: req.lock_after.unwrap_or(cfg.auto_lock_protection),
            connect: JLinkConnectParams {
                jlink_dir: req.jlink_dir.or(cfg.jlink_dir.clone()),
                serial_number,
                device: device.clone(),
                interface: req.interface.unwrap_or(cfg.interface.clone()),
                speed_khz: req.speed_khz.unwrap_or(cfg.speed_khz),
                rtt_address: explicit_rtt,
            },
        };

        self.claim_link(Link::Probe, &cfg);
        let before = self.store.epoch();
        self.store.mark_action();
        let res = if backend == "probe_rs" {
            let _ = self.jlink.disconnect();
            if let Some(ref ep) = elf_path {
                if let Ok(sym) = ElfSymbolizer::load(ep) {
                    self.probe_rs.set_elf_symbolizer(Some(sym));
                }
            }
            let r = self.probe_rs.flash(flash_params, selector)?;
            *self.active_backend.lock().unwrap() = "probe_rs".into();
            r
        } else {
            let _ = self.probe_rs.disconnect();
            let r = self.jlink.flash_and_run(flash_params)?;
            *self.active_backend.lock().unwrap() = "jlink_dll".into();
            r
        };

        *self.rtt_mode.lock().unwrap() = "direct".into();
        // 等复位产生的新 Epoch 入库，紧接着的断言才会以新固件的日志为起点。
        self.store.wait_epoch_after(before, EPOCH_SETTLE);
        let mut val = serde_json::to_value(&res).map_err(|e| e.to_string())?;
        if let Some(ref sha) = res.sha256 {
            // 出厂批量烧录本来就是同一份固件反复写入不同的板子。
            let batch = res.protection.as_ref().is_some_and(|p| p.locked);
            if let Some(warning) = self.repeat_flash_warning(sha, batch) {
                val["loop_warning"] = json!(warning);
            }
        }
        Ok(val)
    }

    fn repeat_flash_warning(&self, sha: &str, batch: bool) -> Option<String> {
        let mut guard = self.flash_loop_guard.lock().unwrap();
        if batch {
            *guard = (None, 0);
        } else if guard.0.as_deref() == Some(sha) {
            guard.1 += 1;
        } else {
            *guard = (Some(sha.to_owned()), 1);
        }
        (guard.1 >= 6).then(|| {
            format!(
                "相同固件已连续烧录 {} 次，建议先检查逻辑修改或 Fault 诊断而非继续重刷",
                guard.1
            )
        })
    }

    /// ESP-IDF 工程：经串口用 esptool 烧录。烧录期间让出串口，完成后接回并复位，
    /// 这样能看到从头开始的启动日志。
    fn flash_esp32(
        &self,
        cfg: &AppConfig,
        project: &str,
        firmware: Option<&str>,
        req: &FlashRequest,
    ) -> Result<Value, String> {
        let started = Instant::now();
        if req.unlock_protection == Some(true) || req.lock_after == Some(true) {
            return Err("读保护选项只适用于 STM32 / GD32，ESP32 不支持".into());
        }
        let root = match detect_project_kind(Some(project), None, None)? {
            (build::ProjectKind::EspIdf, root) => root,
            _ => return Err(format!("不是 ESP-IDF 工程：{project}")),
        };
        let dir = root.parent().unwrap_or(Path::new("."));
        let plan = espidf::flash_plan(dir, req.app_only)?;
        if let Some(fw) = firmware {
            let inside = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
            if !inside(Path::new(fw)).starts_with(inside(&dir.join("build"))) {
                return Err(
                    "ESP-IDF 工程按编译结果整套烧录，不能单独指定其他固件；请清空“独立固件”后重试".into(),
                );
            }
        }
        if let Some(last) = cfg.last_build.as_ref().filter(|b| {
            !b.success && same_project(&b.project_path, project, None)
        }) {
            let built_ms = fs::metadata(&plan.app)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis() as u64);
            if built_ms <= last.finished_ms {
                return Err("最近一次编译失败，现有固件是修改前的旧固件，已拒绝烧录。请先修复编译错误".into());
            }
        }

        let port = self.esp32_port(cfg, req.uart_port.as_deref())?;
        let env = espidf::discover(dir, cfg.idf_path.as_deref())?;
        let baud = req.flash_baud.unwrap_or(cfg.flash_baud).clamp(9600, 4_000_000);

        let uart = self.uart.status();
        let holds_port = uart.active && uart.port.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(&port));
        // 串口正被另一个设备用在别的 COM 口上时，不去打断它。
        let busy_elsewhere = uart.active && !holds_port && self.held_by_other(Link::Uart, cfg).is_some();
        if !busy_elsewhere {
            self.release_link(Link::Uart);
        }
        // 烧录会反复复位芯片，调试器同时访问会互相打断，先断开，完成后再接回。
        let debugging = self.esp_probe_open(cfg);
        if debugging {
            self.release_link(Link::Probe);
        }
        self.stop_demo();
        self.store.mark_action();
        let scope = if req.app_only { "仅程序" } else { "全部分区" };
        self.store.push_device_event(
            cfg.active_device.clone(),
            format!("开始烧录 {} · {port} · {scope} · {} 字节", plan.chip, plan.total_bytes()),
            false,
        );
        let flashed = espidf::flash(&plan, &env, &port, baud);

        progress::update("复位运行", None);
        let name = plan.app.file_name().and_then(|s| s.to_str()).unwrap_or("firmware").to_owned();
        if flashed.is_ok() {
            self.store.push_device_event(
                cfg.active_device.clone(),
                format!("=== FLASHED {name} ({}) ===", plan.chip),
                true,
            );
        }
        // 无论成败都把串口接回来，否则用户会以为设备没有日志了。
        let mut note = None;
        let mut reopened = false;
        if busy_elsewhere {
            note = Some("串口正由其他设备使用，烧录后没有打开这个设备的日志".to_owned());
        } else if flashed.is_ok() || holds_port {
            let _ = self.activate_uart_transport(port.clone(), cfg);
            // 芯片自带的 USB 口复位后会重新枚举，需要等几秒。
            let deadline = Instant::now() + Duration::from_secs(8);
            while !self.uart.status().connected && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(100));
            }
            reopened = self.uart.status().connected;
            if !reopened {
                note = Some(format!("{port} 暂时没有重新出现，恢复后会自动接回日志"));
            } else if flashed.is_ok() {
                let _ = self.uart.pulse_reset(100);
            }
        }
        if debugging {
            let back = (0..5).any(|i| {
                thread::sleep(Duration::from_millis(if i == 0 { 300 } else { 1000 }));
                self.activate_probe_transport(cfg, None).is_ok()
            });
            let text = if back { "调试器已重新连接，之前的断点需要重新设置" } else { "调试器没有自动接回，需要时请重新连接" };
            note = Some(note.map_or_else(|| text.to_owned(), |n| format!("{n}；{text}")));
        }
        flashed.inspect_err(|e| {
            self.store.push_device_event(cfg.active_device.clone(), format!("⚠ {e}"), false);
        })?;
        if let Some(n) = &note {
            self.store.push_device_event(cfg.active_device.clone(), format!("⚠ {n}"), false);
        }

        let sha = jlink::compute_file_sha256(&plan.app).ok();
        let mut val = json!({
            "firmware_path": plan.app.display().to_string(),
            "elf_path": plan.elf.as_ref().map(|p| p.display().to_string()),
            "rtt_address": null,
            "bytes_written": plan.total_bytes(),
            "skipped_identical": false,
            "sha256": sha,
            "rtt_attached": false,
            "up_channels": [],
            "down_channels": [],
            "duration_ms": started.elapsed().as_millis() as u64,
            "protection": null,
            "tool": "esptool",
            "chip": plan.chip,
            "port": port,
            "app_only": req.app_only,
            "files": plan.files,
            "uart_reopened": reopened,
            "note": note,
        });
        if let Some(warning) = sha.and_then(|s| self.repeat_flash_warning(&s, false)) {
            val["loop_warning"] = json!(warning);
        }
        Ok(val)
    }

    fn esp32_port(&self, cfg: &AppConfig, requested: Option<&str>) -> Result<String, String> {
        let given = requested
            .or(cfg.uart_port.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(p) = given {
            return validate_com_name(p);
        }
        // 303A 是乐鑫的 USB 厂商号：S3 / C3 等芯片自带的 USB 口。只有唯一一个时才自动选用。
        let native: Vec<String> = list_serial_ports()
            .into_iter()
            .filter(|p| p.hardware_id.as_deref().is_some_and(|h| h.to_ascii_uppercase().contains("VID_303A")))
            .map(|p| p.port)
            .collect();
        match native.as_slice() {
            [one] => Ok(one.clone()),
            [] => Err("请先选择 ESP32 所在的 COM 串口".into()),
            many => Err(format!("检测到多个 ESP32（{}），请选择要烧录的串口", many.join(" / "))),
        }
    }

    pub fn maybe_annotate_crash_line(&self, row: &Row) {
        let text = row.text.as_str();
        if row.source == "SYS" || !is_crash_or_assert_line(text) {
            return;
        }
        let cfg = self.config.lock().unwrap().view(row.device.as_deref());
        let Some(path) = self.resolve_active_elf_path(&cfg) else {
            return;
        };
        if !path.is_file() {
            return;
        }
        let mtime = fs::metadata(&path).and_then(|m| m.modified()).ok();
        let locs = {
            let mut guard = self.cached_sym.lock().unwrap();
            let cache_hit = guard
                .as_ref()
                .is_some_and(|(cp, cm, _)| *cp == path && *cm == mtime);
            if !cache_hit {
                match ElfSymbolizer::load(&path) {
                    Ok(sym) => *guard = Some((path, mtime, sym)),
                    Err(_) => return,
                }
            }
            guard.as_ref().unwrap().2.resolve_inline_addresses(text)
        };
        if locs.is_empty() {
            return;
        }
        let desc: Vec<String> = locs
            .into_iter()
            .map(|l| {
                let func = l.function.unwrap_or_else(|| "?".into());
                match (l.file, l.line) {
                    (Some(f), Some(ln)) => format!("{} -> {func} ({f}:{ln})", l.address),
                    _ => format!("{} -> {func}", l.address),
                }
            })
            .collect();
        self.store
            .push_device_alert(row.device.clone(), format!("SYM: {}", desc.join(" | ")));
    }

    pub fn resolve_svd(&self, svd_override: Option<&str>) -> Result<Arc<SvdIndex>, String> {
        let cfg = self.link_config(Link::Probe);
        let mut svd_hint: Option<String> = None;
        if let Some(proj) = cfg.project_path.as_deref() {
            if let Ok(info) = inspect_uvprojx(Path::new(proj)) {
                let t = cfg
                    .target_name
                    .as_deref()
                    .and_then(|n| info.targets.iter().find(|t| t.name.eq_ignore_ascii_case(n)))
                    .unwrap_or(&info.targets[0]);
                svd_hint = t.svd_hint.clone();
            }
        }
        let path = discover_svd_file(
            svd_override.or(cfg.svd_path.as_deref()),
            svd_hint.as_deref(),
            cfg.uv4_path.as_deref(),
            cfg.jlink_dir.as_deref(),
            cfg.device.as_deref(),
        )
        .ok_or_else(|| {
            "未自动找到匹配芯片的 CMSIS-SVD 文件，请在左侧配置或参数中指定 svd_path".to_owned()
        })?;

        let mut guard = self.cached_svd.lock().unwrap();
        if let Some((ref cached_path, ref idx)) = *guard {
            if *cached_path == path {
                return Ok(idx.clone());
            }
        }
        let idx = Arc::new(SvdIndex::load(&path)?);
        *guard = Some((path, idx.clone()));
        Ok(idx)
    }

    pub fn list_svd_peripherals(
        &self,
        svd_override: Option<&str>,
        filter: Option<&str>,
    ) -> Result<Value, String> {
        let idx = self.resolve_svd(svd_override)?;
        let list = idx.list_peripherals(filter);
        Ok(json!({
            "svd_path": idx.path,
            "device": idx.device_name,
            "count": list.len(),
            "peripherals": list,
        }))
    }

    pub fn read_svd_peripheral(
        &self,
        svd_override: Option<&str>,
        peripheral: &str,
        register: Option<&str>,
        include_side_effects: bool,
    ) -> Result<Value, String> {
        let idx = self.resolve_svd(svd_override)?;
        let periph = idx.get_peripheral(peripheral)?;
        let single = register.map(str::trim).filter(|s| !s.is_empty());
        let mut skipped: Vec<Value> = Vec::new();
        let target_regs: Vec<_> = match single {
            Some(rname) => {
                let found = periph
                    .registers
                    .iter()
                    .find(|r| r.name.eq_ignore_ascii_case(rname))
                    .ok_or_else(|| format!("外设 {} 中未找到寄存器 `{rname}`", periph.name))?;
                vec![found]
            }
            None => periph
                .registers
                .iter()
                .take(SVD_BULK_LIMIT)
                .filter(|reg| {
                    let hazard = bulk_read_hazard(periph, reg).filter(|_| !include_side_effects);
                    if let Some(reason) = &hazard {
                        skipped.push(json!({
                            "name": reg.name,
                            "address": format!("0x{:08X}", reg.address),
                            "reason": reason,
                        }));
                    }
                    hazard.is_none()
                })
                .collect(),
        };

        let read_one = |reg: &svd::SvdRegisterInfo| -> Result<_, String> {
            let addr = u32::try_from(reg.address)
                .map_err(|_| format!("寄存器地址超出 32 位范围: 0x{:X}", reg.address))?;
            let width = match reg.size_bits {
                8 => 1,
                16 => 2,
                _ => 4,
            };
            let bytes = self.target_read_mem(addr, width as usize, width)?;
            let raw = bytes
                .iter()
                .take(4)
                .enumerate()
                .fold(0u32, |acc, (i, b)| acc | u32::from(*b) << (i * 8));
            Ok(decode_register_value(reg, raw))
        };
        let mut decoded = Vec::with_capacity(target_regs.len());
        let mut first_err = None;
        for reg in target_regs {
            match read_one(reg) {
                Ok(v) => decoded.push(v),
                Err(e) => {
                    skipped.push(json!({
                        "name": reg.name,
                        "address": format!("0x{:08X}", reg.address),
                        "reason": format!("读取失败：{e}"),
                    }));
                    first_err.get_or_insert(e);
                }
            }
        }
        // 个别寄存器不可访问（时钟未开、保留区）不影响其余；全部失败则如实报错。
        if let (true, Some(e)) = (decoded.is_empty(), first_err) {
            return Err(e);
        }

        Ok(json!({
            "svd_path": idx.path,
            "peripheral": periph.name,
            "base_address": format!("0x{:08X}", periph.base_address),
            "truncated": single.is_none() && periph.registers.len() > SVD_BULK_LIMIT,
            "registers": decoded,
            "skipped": skipped,
        }))
    }

    pub fn resolve_address_or_symbol(&self, raw: &str, elf_override: Option<&str>) -> Result<u32, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("地址或符号不能为空".into());
        }
        if trimmed.starts_with("0x") || trimmed.starts_with("0X") || trimmed.chars().all(|c| c.is_ascii_digit()) {
            return parse_hex_addr(trimmed);
        }
        let cfg = self.link_config(Link::Probe);
        let elf = elf_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.resolve_active_elf_path(&cfg))
            .ok_or_else(|| format!("解析符号 `{trimmed}` 需要已编译或指定的 .axf/.elf 固件"))?;
        let sym = find_symbol(&elf, trimmed)?;
        Ok(sym.addr_u32)
    }

    pub fn read_memory(&self, addr_or_sym: &str, size: usize, width: u32) -> Result<Value, String> {
        let addr = self.resolve_address_or_symbol(addr_or_sym, None)?;
        let bytes = self.target_read_mem(addr, size.clamp(1, 16 * 1024), width)?;
        let hex = bytes
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(" ");
        let words: Vec<String> = bytes
            .chunks_exact(4)
            .map(|c| format!("0x{:08X}", u32::from_le_bytes([c[0], c[1], c[2], c[3]])))
            .collect();
        Ok(json!({
            "address": format!("0x{addr:08X}"),
            "size": bytes.len(),
            "hex": hex,
            "words_le": words,
        }))
    }

    pub fn write_memory(&self, addr_or_sym: &str, hex_data: &str, width: u32) -> Result<Value, String> {
        let addr = self.resolve_address_or_symbol(addr_or_sym, None)?;
        let data = parse_hex_bytes(hex_data)?;
        let written = self.target_write_mem(addr, data, width)?;
        Ok(json!({
            "ok": true,
            "address": format!("0x{addr:08X}"),
            "bytes_written": written,
        }))
    }

    pub fn read_variable(&self, name: &str, kind_hint: Option<&str>, size_override: Option<usize>) -> Result<Value, String> {
        let cfg = self.link_config(Link::Probe);
        let elf = self
            .resolve_active_elf_path(&cfg)
            .ok_or_else(|| "需要可用的 .axf/.elf 符号表才能按变量名读取".to_owned())?;
        let sym = find_symbol(&elf, name)?;
        let sz = size_override
            .unwrap_or_else(|| (sym.size as usize).clamp(1, 256))
            .clamp(1, 256);
        let width = match sz {
            1 => 1,
            2 => 2,
            4 => 4,
            _ => 0,
        };
        let bytes = self.target_read_mem(sym.addr_u32, sz, width)?;
        let hex = bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ");
        let scalar: Value = match kind_hint.unwrap_or("").trim().to_ascii_lowercase().as_str() {
            "i8" if !bytes.is_empty() => json!(bytes[0] as i8),
            "u8" if !bytes.is_empty() => json!(bytes[0]),
            "i16" if bytes.len() >= 2 => json!(i16::from_le_bytes([bytes[0], bytes[1]])),
            "u16" if bytes.len() >= 2 => json!(u16::from_le_bytes([bytes[0], bytes[1]])),
            "i32" if bytes.len() >= 4 => json!(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
            "f32" if bytes.len() >= 4 => json!(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
            "f64" if bytes.len() == 8 => json!(f64::from_le_bytes(bytes[..8].try_into().unwrap())),
            "i64" if bytes.len() == 8 => json!(i64::from_le_bytes(bytes[..8].try_into().unwrap())),
            _ if bytes.len() == 8 => json!(u64::from_le_bytes(bytes[..8].try_into().unwrap())),
            _ if bytes.len() == 4 => json!(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
            _ if bytes.len() == 2 => json!(u16::from_le_bytes([bytes[0], bytes[1]])),
            _ if bytes.len() == 1 => json!(bytes[0]),
            _ => Value::Null,
        };
        Ok(json!({
            "symbol": sym,
            "value": scalar,
            "hex": hex,
        }))
    }

    pub fn write_variable(&self, name: &str, kind: Option<&str>, value_str: &str) -> Result<Value, String> {
        let cfg = self.link_config(Link::Probe);
        let elf = self
            .resolve_active_elf_path(&cfg)
            .ok_or_else(|| "需要可用的 .axf/.elf 符号表才能按变量名写入".to_owned())?;
        let sym = find_symbol(&elf, name)?;
        if sym.kind.to_ascii_lowercase().contains("func") {
            return Err(format!("`{}` 是函数而不是变量，已拒绝写入", sym.name));
        }
        let (bytes, width) = encode_variable(kind, value_str, sym.size)?;
        let written = self.target_write_mem(sym.addr_u32, bytes, width)?;
        Ok(json!({
            "ok": true,
            "symbol": sym.name,
            "address": sym.address,
            "bytes_written": written,
        }))
    }

    pub fn expect_logs(&self, req: ExpectRequest) -> Result<Value, String> {
        let after = self.store.resolve_after(req.after, req.session.as_deref());
        let mut patterns = req.patterns.unwrap_or_default();
        if patterns.is_empty() {
            if let Some(p) = req.pattern {
                patterns.push(p);
            }
        }
        let fail_patterns = req.fail_patterns.unwrap_or_default();
        let mut res = self.store.expect_logs(
            &patterns,
            &fail_patterns,
            after,
            req.regex,
            Scope { source: req.source.as_deref(), device: req.log_device.as_deref() },
            req.epoch,
            req.timeout_ms.unwrap_or(10_000),
        )?;

        res["after"] = json!(after);

        let cfg = self.link_config(Link::Probe);
        let timed_out = res["timed_out"].as_bool() == Some(true);
        if timed_out && cfg.no_auto_halt {
            res["diagnosis_skipped"] = json!(NO_AUTO_HALT_NOTE);
        } else if timed_out && req.on_timeout_diagnose != Some(false) {
            let elf = self.resolve_active_elf_path(&cfg);
            if self.active_probe_status().connected {
                let sample = |elf_p: Option<PathBuf>| {
                    if self.use_probe_rs_active() {
                        self.probe_rs.sample_pc().ok().flatten()
                    } else {
                        self.jlink.sample_pc(elf_p).ok().flatten()
                    }
                };
                let pc1 = sample(elf.clone());
                thread::sleep(Duration::from_millis(80));
                let pc2 = sample(elf);
                res["hang_probe"] = json!({
                    "pc_sample_1": pc1,
                    "pc_sample_2": pc2,
                });
                if let Ok(diag) = self.diagnose(None) {
                    res["timeout_diagnosis"] = diag;
                }
            }
        }
        Ok(res)
    }

    /// 诊断需要短暂暂停 CPU；`diagnose = false` 或实时目标保护开启时只读状态与日志。
    pub fn snapshot(&self, log_tail: usize, diagnose: bool) -> Value {
        let protected = self.link_config(Link::Probe).no_auto_halt;
        let status = self.status_json_with_refresh(false);
        let logs = self.store.query_page(&LogQuery {
            tail: Some(log_tail.clamp(10, 200)),
            compact: true,
            ..Default::default()
        });
        let diag = if diagnose && !protected && self.active_probe_status().connected {
            self.diagnose(None).ok()
        } else {
            None
        };
        let footprint = self.prev_footprint.lock().unwrap().as_ref().map(|(_, fp)| fp.clone());
        json!({
            "status": status,
            "logs": logs,
            "diagnosis": diag,
            "diagnosis_skipped": (diagnose && protected).then_some(NO_AUTO_HALT_NOTE),
            "footprint": footprint,
        })
    }

    pub fn target_power(&self, action: &str) -> Result<Value, String> {
        let act = action.trim().to_ascii_lowercase();
        let label = match act.as_str() {
            "on" => "开启",
            "off" => "关闭",
            "cycle" => "断电重启",
            _ => return Err(format!("不支持的电源动作 `{action}`（支持 on / off / cycle）")),
        };
        let custom = self
            .link_config(Link::Probe)
            .power_cycle_cmd
            .filter(|s| !s.trim().is_empty());
        // 上电后设备立刻输出启动日志，先切分 Epoch 再动作。
        let announce = |via: &str| {
            self.store.push_link_event(
                Link::Probe,
                format!("=== {via}供电{label} ==="),
                act != "off",
            );
        };

        if let Some(custom) = custom {
            announce("外部电源脚本：");
            let mut cmd = shell_command(&custom.replace("{action}", &act));
            cmd.env("PROBEDOCK_POWER_ACTION", &act)
                .stdin(std::process::Stdio::null());
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            let out = cmd
                .output()
                .map_err(|e| format!("执行自定义电源脚本失败: {e}"))?;
            if !out.status.success() {
                self.store.push(
                    "SYS".into(),
                    None,
                    None,
                    format!("⚠ 电源脚本返回失败 ({})", out.status),
                    false,
                );
            }
            return Ok(json!({
                "ok": out.status.success(),
                "mode": "custom_cmd",
                "action": act,
                "status_code": out.status.code(),
                "stdout": discover::decode_windows_text(&out.stdout),
                "stderr": discover::decode_windows_text(&out.stderr),
            }));
        }

        if self.use_probe_rs_active() {
            return Err(
                "当前探针（ST-Link / CMSIS-DAP，probe-rs 后端）不能控制目标供电；请在设置中填写外部电源脚本，或改用 J-Link"
                    .into(),
            );
        }
        if !self.jlink.status().connected {
            return Err("J-Link 未连接，无法控制 5V 供电".into());
        }
        announce("J-Link 5V ");
        match act.as_str() {
            "on" => self.jlink.set_target_power(true)?,
            "off" => self.jlink.set_target_power(false)?,
            _ => {
                self.jlink.set_target_power(false)?;
                thread::sleep(Duration::from_millis(500));
                self.jlink.set_target_power(true)?;
            }
        }
        Ok(json!({ "ok": true, "action": act }))
    }

    pub fn diagnose(&self, elf_override: Option<&str>) -> Result<Value, String> {
        let cfg = self.link_config(Link::Probe);
        let elf_path = elf_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.resolve_active_elf_path(&cfg));
        let diag = if self.use_probe_rs_active() {
            if let Some(ref ep) = elf_path {
                if let Ok(sym) = ElfSymbolizer::load(ep) {
                    self.probe_rs.set_elf_symbolizer(Some(sym));
                }
            }
            self.probe_rs.diagnose()?
        } else {
            self.jlink.diagnose(elf_path)?
        };
        serde_json::to_value(&diag).map_err(|e| e.to_string())
    }

    pub fn refresh_probes(&self, custom_jlink_dir: Option<&str>) -> Result<Vec<ProbeListEntry>, String> {
        let jlink_key = custom_jlink_dir.map(str::to_owned);
        let env = discover_environment(custom_jlink_dir, None);
        let dll_res = self.jlink.list_probes(jlink_key.clone());
        let prs_probes = list_probe_rs_probes(&env.usb_probes);

        match dll_res {
            Ok(dll_probes) => {
                let merged = merge_probe_lists(&dll_probes, &prs_probes, &env.usb_probes);
                *self.cached_probes.lock().unwrap() = Some((jlink_key, merged.clone(), None));
                Ok(merged)
            }
            Err(err) => {
                if !prs_probes.is_empty() {
                    let merged = merge_probe_lists(&[], &prs_probes, &env.usb_probes);
                    *self.cached_probes.lock().unwrap() =
                        Some((jlink_key, merged.clone(), Some(err)));
                    Ok(merged)
                } else {
                    *self.cached_probes.lock().unwrap() =
                        Some((jlink_key, Vec::new(), Some(err.clone())));
                    Err(err)
                }
            }
        }
    }

    pub fn status_json(&self) -> Value {
        self.status_json_with_refresh(false)
    }

    pub fn status_json_with_refresh(&self, refresh: bool) -> Value {
        let cfg = self.config.lock().unwrap().clone();

        let env = {
            let mut guard = self.cached_env.lock().unwrap();
            let hit = guard.as_ref().is_some_and(|(jd, up, _)| {
                !refresh && *jd == cfg.jlink_dir && *up == cfg.uv4_path
            });
            if hit {
                guard.as_ref().unwrap().2.clone()
            } else {
                let fresh = discover_environment(cfg.jlink_dir.as_deref(), cfg.uv4_path.as_deref());
                *guard = Some((cfg.jlink_dir.clone(), cfg.uv4_path.clone(), fresh.clone()));
                fresh
            }
        };

        let (probes, probes_error) = {
            let cached = {
                let guard = self.cached_probes.lock().unwrap();
                if !refresh {
                    guard
                        .as_ref()
                        .filter(|(jd, _, _)| *jd == cfg.jlink_dir)
                        .map(|(_, p, e)| (p.clone(), e.clone()))
                } else {
                    None
                }
            };
            match cached {
                Some(pair) => pair,
                None => match self.refresh_probes(cfg.jlink_dir.as_deref()) {
                    Ok(p) => (p, None),
                    Err(e) => (Vec::new(), Some(e)),
                },
            }
        };

        let jl = self.active_probe_status();
        let active_backend = self.active_backend.lock().unwrap().clone();
        let uart = self.uart.status();
        let telnet = self.telnet.status();
        let rtt_mode = self.rtt_mode.lock().unwrap().clone();
        let demo = *self.demo_active.lock().unwrap();
        let meta = self.store.meta();
        json!({
            "service_port": PORT,
            "config_path": self.config_path.display().to_string(),
            "config": cfg,
            "session": meta,
            "demo": demo,
            "rtt_mode": rtt_mode,
            "active_backend": active_backend,
            "jlink": jl,
            "uart": uart,
            "telnet": telnet,
            "probes": probes,
            "probes_error": probes_error,
            "environment": env,
            "job": progress::current(),
            "devices": self.devices_json(),
            "esp_idf": uses_esp_idf(&cfg),
            // 界面据此说明当前芯片为什么不能自动加解读保护。
            "protection_unsupported": cfg
                .device
                .as_deref()
                .filter(|d| !d.trim().is_empty())
                .and_then(|d| protection::check_supported(d).err()),
            "probe_device": self.store.link_device(Link::Probe),
            "uart_device": self.store.link_device(Link::Uart),
            "exe_path": std::env::current_exe().ok().map(|p| p.display().to_string()),
        })
    }
}

fn pump_jlink_events(daemon: Arc<Daemon>, rx: mpsc::Receiver<JLinkEvent>) {
    let mut framers: BTreeMap<(String, u32), (String, LineFramer)> = BTreeMap::new();
    loop {
        match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(JLinkEvent::Log {
                source,
                channel,
                channel_name,
                bytes,
            }) => {
                let ch = channel.unwrap_or(0);
                let name = channel_name.clone().unwrap_or_else(|| format!("ch{ch}"));
                if source == "RTT" && daemon.rtt_raw_framing.load(Ordering::Relaxed) {
                    if let Some(entry) = framers.get_mut(&(source.clone(), ch)) {
                        if let Some(tail) = entry.1.flush_now() {
                            let row = daemon.store.push(
                                source.clone(),
                                Some(ch),
                                Some(name.clone()),
                                tail,
                                false,
                            );
                            daemon.maybe_annotate_crash_line(&row);
                        }
                    }
                    for line in format_raw_hex_lines(&bytes) {
                        daemon.store.push(
                            source.clone(),
                            Some(ch),
                            Some(name.clone()),
                            line,
                            false,
                        );
                    }
                } else {
                    let entry = framers
                        .entry((source.clone(), ch))
                        .or_insert_with(|| (name.clone(), LineFramer::new()));
                    entry.0 = name.clone();
                    for line in entry.1.feed(&bytes) {
                        let row = daemon.store.push(
                            source.clone(),
                            Some(ch),
                            Some(name.clone()),
                            line,
                            false,
                        );
                        daemon.maybe_annotate_crash_line(&row);
                    }
                }
            }
            Ok(JLinkEvent::Sys { text }) => {
                daemon.store.push_link_event(Link::Probe, text, false);
            }
            Ok(JLinkEvent::Epoch { text }) => {
                for ((src, ch), (name, framer)) in &mut framers {
                    if let Some(tail) = framer.flush_now() {
                        let row = daemon.store.push(
                            src.clone(),
                            Some(*ch),
                            Some(name.clone()),
                            tail,
                            false,
                        );
                        daemon.maybe_annotate_crash_line(&row);
                    }
                }
                daemon.store.push_link_event(Link::Probe, text, true);
            }
            Ok(JLinkEvent::CoreReset) => daemon.store.note_core_reset(),
            Ok(JLinkEvent::ChannelsChanged { up, .. }) => {
                let valid_ids: Vec<u32> = up.iter().map(|c| c.index).collect();
                framers.retain(|(src, id), _| src != "RTT" || valid_ids.contains(id));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                for ((src, ch), (name, framer)) in &mut framers {
                    if let Some(line) = framer.flush_if_idle(Duration::from_millis(IDLE_FLUSH_MS)) {
                        let row = daemon.store.push(
                            src.clone(),
                            Some(*ch),
                            Some(name.clone()),
                            line,
                            false,
                        );
                        daemon.maybe_annotate_crash_line(&row);
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn pump_stream_events(daemon: Arc<Daemon>, rx: mpsc::Receiver<StreamEvent>) {
    while let Ok(ev) = rx.recv() {
        match ev {
            StreamEvent::Line {
                source,
                channel,
                channel_name,
                text,
            } => {
                let row = daemon
                    .store
                    .push(source, channel, channel_name, text, false);
                daemon.maybe_annotate_crash_line(&row);
            }
            StreamEvent::Sys { text } => {
                let link = if text.starts_with("UART") { Link::Uart } else { Link::Probe };
                daemon.store.push_link_event(link, text, false);
            }
        }
    }
}

fn spawn_demo_feeder(daemon: Arc<Daemon>) {
    let stop = Arc::new(AtomicBool::new(false));
    if let Some(prev) = daemon.demo_stop.lock().unwrap().replace(stop.clone()) {
        prev.store(true, Ordering::Relaxed);
    }
    *daemon.demo_active.lock().unwrap() = true;
    daemon.store.set_label("模拟采集");
    thread::spawn(move || {
        for n in 0u64.. {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let (src, ch, text) = if n % 17 == 12 {
                ("UART", None, format!("WARN rx queue high · sample={n}"))
            } else if n % 3 == 0 {
                ("UART", None, format!("adc vref={} mV", 3290 + n % 21))
            } else {
                ("RTT", Some(0), format!("scheduler tick={} ms", n * 250))
            };
            daemon
                .store
                .push(src.into(), ch, ch.map(|_| "Terminal".into()), text, false);
            for _ in 0..5 {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    });
}

fn handle_http(mut socket: TcpStream, daemon: &Arc<Daemon>, token: &str) -> io::Result<()> {
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    socket.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(&mut socket);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let name = k.to_ascii_lowercase();
            if matches!(name.as_str(), "host" | "origin" | "content-length" | "content-type" | "authorization")
                && headers.insert(name, v.trim().to_owned()).is_some()
            {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "duplicate HTTP header"));
            }
        }
    }

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("");
    let (path, query) = raw_target.split_once('?').unwrap_or((raw_target, ""));

    let header = |name: &str| headers.get(name).map(String::as_str);
    let (status, mime, resp_body) = match http_auth::authorize(
        method,
        header("host").unwrap_or(""),
        header("origin"),
        header("content-type"),
        header("authorization"),
        token,
    ) {
        Err((status, message)) => json_err(status, message),
        Ok(()) => match header("content-length").unwrap_or("0").parse::<usize>() {
            Ok(content_len) if content_len <= 2 * 1024 * 1024 => {
                let mut body = vec![0; content_len];
                reader.read_exact(&mut body)?;
                route_http(method, path, query, &body, daemon)
            }
            Ok(_) => json_err("413 Payload Too Large", "请求正文过大"),
            Err(_) => json_err("400 Bad Request", "Content-Length 无效"),
        },
    };

    write!(
        socket,
        "HTTP/1.0 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n",
        resp_body.len()
    )?;
    socket.write_all(&resp_body)
}

fn parse_query_params(qs: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                    if let Ok(b) = u8::from_str_radix(hex, 16) {
                        out.push(b);
                        i += 3;
                        continue;
                    }
                }
                out.push(bytes[i]);
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn json_ok(val: Value) -> (&'static str, &'static str, Vec<u8>) {
    (
        "200 OK",
        "application/json; charset=utf-8",
        serde_json::to_vec(&val).unwrap_or_else(|_| b"{}".to_vec()),
    )
}

fn json_err(code: &'static str, msg: impl Into<String>) -> (&'static str, &'static str, Vec<u8>) {
    let msg = msg.into();
    (
        code,
        "application/json; charset=utf-8",
        serde_json::to_vec(&json!({ "error": msg })).unwrap_or_default(),
    )
}

fn parse_json_body<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, String> {
    if bytes.is_empty() {
        return serde_json::from_str("{}").map_err(|e| format!("请求体不能为空：{e}"));
    }
    serde_json::from_slice(bytes).map_err(|e| format!("JSON 参数无效：{e}"))
}

fn find_tracebench_html() -> Option<Vec<u8>> {
    for name in ["ProbeDock.html", "Tracebench.html"] {
        if let Ok(exe) = std::env::current_exe() {
            let beside = exe.with_file_name(name);
            if let Ok(b) = fs::read(&beside) {
                return Some(b);
            }
            for ancestor in exe.ancestors().take(5) {
                let candidate = ancestor.join("dist").join(name);
                if let Ok(b) = fs::read(&candidate) {
                    return Some(b);
                }
            }
        }
        if let Ok(b) = fs::read(format!("dist/{name}")) {
            return Some(b);
        }
        if let Ok(b) = fs::read(format!("target/delivery/{name}")) {
            return Some(b);
        }
    }
    None
}

fn route_http(
    method: &str,
    path: &str,
    query: &str,
    body: &[u8],
    daemon: &Arc<Daemon>,
) -> (&'static str, &'static str, Vec<u8>) {
    let params = parse_query_params(query);
    if method == "POST" {
        if let Some(e) = daemon.refuse_unsupported(path, body) {
            return json_err("400 Bad Request", e);
        }
        if let Err(e) = daemon.route_to_device(path, body) {
            return json_err("400 Bad Request", e);
        }
    }
    match (method, path) {
        ("GET", "/") => match find_tracebench_html() {
            Some(bytes) => ("200 OK", "text/html; charset=utf-8", bytes),
            None => (
                "404 Not Found",
                "text/plain; charset=utf-8",
                b"Open the Tauri desktop client or place ProbeDock.html beside trace-capture.exe."
                    .to_vec(),
            ),
        },
        ("GET", "/api/logs") => {
            let after = params
                .get("after")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let limit = params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(DEFAULT_BATCH);
            let epoch = params.get("epoch").and_then(|s| s.parse::<u64>().ok());
            let channel = params.get("channel").and_then(|s| s.parse::<u32>().ok());
            let source = params.get("source").cloned();
            let contains = params.get("contains").cloned();
            let include_raw = params.get("raw").is_some_and(|v| v == "1" || v == "true");
            let compact = params.get("compact").is_some_and(|v| v == "1" || v == "true");
            let tail = params.get("tail").and_then(|s| s.parse::<usize>().ok());
            json_ok(daemon.store.query_page(&LogQuery {
                after,
                session: params.get("session").cloned(),
                limit,
                tail,
                epoch,
                source,
                device: params.get("device").cloned(),
                channel,
                contains,
                include_raw,
                compact,
            }))
        }
        ("GET", "/api/logs/summarize") => {
            let epoch = params.get("epoch").and_then(|s| s.parse::<u64>().ok());
            let source = Scope {
                source: params.get("source").map(String::as_str),
                device: params.get("device").map(String::as_str),
            };
            let max_rows = params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(2000);
            json_ok(daemon.store.summarize_logs(epoch, source, max_rows))
        }
        ("GET", "/api/logs/compare") => {
            let Some(ea) = params.get("epoch_a").and_then(|s| s.parse::<u64>().ok()) else {
                return json_err("400 Bad Request", "epoch_a 不能为空");
            };
            let Some(eb) = params.get("epoch_b").and_then(|s| s.parse::<u64>().ok()) else {
                return json_err("400 Bad Request", "epoch_b 不能为空");
            };
            let source = Scope {
                source: params.get("source").map(String::as_str),
                device: params.get("device").map(String::as_str),
            };
            json_ok(daemon.store.compare_epochs(ea, eb, source))
        }
        ("POST", "/api/expect") => match parse_json_body::<ExpectRequest>(body) {
            Ok(req) => match daemon.expect_logs(req) {
                Ok(v) => json_ok(v),
                Err(e) => json_err("400 Bad Request", e),
            },
            Err(e) => json_err("400 Bad Request", e),
        },
        ("POST", "/api/snapshot") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let tail = v["tail"].as_u64().unwrap_or(50) as usize;
            json_ok(daemon.snapshot(tail, v["diagnose"].as_bool().unwrap_or(true)))
        }
        ("GET", "/api/wait") => {
            let after = daemon.store.resolve_after(
                params.get("after").and_then(|s| s.parse::<u64>().ok()),
                params.get("session").map(String::as_str),
            );
            let pattern = params.get("pattern").cloned().unwrap_or_default();
            if pattern.is_empty() {
                return json_err("400 Bad Request", "pattern 参数不能为空");
            }
            let use_regex = params.get("regex").is_some_and(|v| v == "1" || v == "true");
            let source = Scope {
                source: params.get("source").map(String::as_str),
                device: params.get("device").map(String::as_str),
            };
            let epoch = params.get("epoch").and_then(|s| s.parse::<u64>().ok());
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(10_000);
            match daemon
                .store
                .wait_for_match(after, &pattern, use_regex, source, epoch, timeout_ms)
            {
                Ok(mut v) => {
                    v["after"] = json!(after);
                    json_ok(v)
                }
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("GET", "/api/status") => {
            let refresh = params.get("refresh").is_some_and(|v| v == "1" || v == "true");
            let mut status = daemon.status_json_with_refresh(refresh);
            status["http_auth"] = json!(1);
            status["version"] = json!(update::VERSION);
            json_ok(status)
        }
        ("GET", "/api/ports") => json_ok(json!({ "ports": list_serial_ports() })),
        ("GET", "/api/probes") => {
            let jlink_dir = params
                .get("jlink_dir")
                .cloned()
                .or_else(|| daemon.config.lock().unwrap().jlink_dir.clone());
            match daemon.refresh_probes(jlink_dir.as_deref()) {
                Ok(probes) => json_ok(json!({ "probes": probes })),
                Err(e) => json_err("500 Internal Server Error", e),
            }
        }
        ("GET", "/api/sessions") => match daemon.store.list_sessions() {
            Ok(v) => json_ok(v),
            Err(e) => json_err("500 Internal Server Error", e.to_string()),
        },
        ("GET", "/api/sessions/read") => {
            let file = params.get("file").map(String::as_str).unwrap_or("");
            let offset = params
                .get("offset")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            let limit = params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(400);
            let source = params.get("source").map(String::as_str);
            let contains = params.get("contains").map(String::as_str);
            match daemon
                .store
                .read_session_file(file, offset, limit, source, contains)
            {
                Ok(v) => json_ok(v),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("POST", "/api/framing") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let rf = v["rtt_framing"].as_str();
            let uf = v["uart_framing"].as_str();
            match daemon.set_framing(rf, uf) {
                Ok(result) => json_ok(result),
                Err(e) => json_err("500 Internal Server Error", format!("保存配置失败：{e}")),
            }
        }
        ("GET", "/api/config") => {
            let cfg = daemon.config.lock().unwrap().clone();
            json_ok(json!({ "path": daemon.config_path.display().to_string(), "config": cfg }))
        }
        ("POST", "/api/config") => match parse_json_body::<AppConfig>(body) {
            Ok(cfg) => match daemon.replace_settings(cfg) {
                Ok((path, clean)) => json_ok(json!({ "ok": true, "path": path.display().to_string(), "config": clean })),
                Err(e) => json_err("400 Bad Request", e),
            },
            Err(e) => json_err("400 Bad Request", e),
        },
        ("GET", "/api/devices") => json_ok(json!({ "devices": daemon.devices_json() })),
        ("GET", "/api/capabilities") => match daemon.capabilities(params.get("device").map(String::as_str)) {
            Ok(v) => json_ok(v),
            Err(e) => json_err("400 Bad Request", e),
        },
        ("POST", "/api/devices") => match parse_json_body::<DeviceRequest>(body) {
            Ok(req) => match daemon.manage_devices(req) {
                Ok(v) => json_ok(v),
                Err(e) => json_err("400 Bad Request", e),
            },
            Err(e) => json_err("400 Bad Request", e),
        },
        ("POST", "/api/connect") => match parse_json_body::<ConnectRequest>(body) {
            Ok(req) => match daemon.connect(req) {
                Ok(st) => json_ok(st),
                Err(e) => json_err("400 Bad Request", e),
            },
            Err(e) => json_err("400 Bad Request", e),
        },
        ("POST", "/api/jlink/connect") => match parse_json_body::<ConnectRequest>(body) {
            Ok(req) => match daemon.connect_jlink(req) {
                Ok(st) => json_ok(st),
                Err(e) => json_err("400 Bad Request", e),
            },
            Err(e) => json_err("400 Bad Request", e),
        },
        ("POST", "/api/jlink/disconnect") => json_ok(daemon.disconnect_jlink()),
        ("POST", "/api/uart/connect") => match parse_json_body::<ConnectRequest>(body) {
            Ok(req) => match daemon.connect_uart(req) {
                Ok(st) => json_ok(st),
                Err(e) => json_err("400 Bad Request", e),
            },
            Err(e) => json_err("400 Bad Request", e),
        },
        ("POST", "/api/uart/disconnect") => json_ok(daemon.disconnect_uart()),
        ("POST", "/api/disconnect") => {
            daemon.disconnect_all();
            json_ok(daemon.status_json())
        }
        ("POST", "/api/uart/lines") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let dtr = v["dtr"].as_bool();
            let rts = v["rts"].as_bool();
            match daemon.set_uart_lines(dtr, rts) {
                Ok(res) => json_ok(res),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("POST", "/api/send") => match parse_json_body::<SendRequest>(body) {
            Ok(req) => match daemon.send(req) {
                Ok(v) => json_ok(v),
                Err(e) => json_err("400 Bad Request", e),
            },
            Err(e) => json_err("400 Bad Request", e),
        },
        ("POST", "/api/project/inspect") => match parse_json_body::<Value>(body) {
            Ok(v) => {
                let path_str = v["path"]
                    .as_str()
                    .or_else(|| v["project_path"].as_str())
                    .unwrap_or("")
                    .trim();
                let toolchain = v["toolchain"].as_str();
                if path_str.is_empty() && toolchain.is_none() {
                    return json_err("400 Bad Request", "path 不能为空");
                }
                let p = Path::new(path_str);
                let ext = p
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if ext == "axf" || ext == "elf" || ext == "out" {
                    match inspect_elf(p) {
                        Ok(info) => json_ok(json!({ "kind": "elf", "elf": info })),
                        Err(e) => json_err("400 Bad Request", e),
                    }
                } else {
                    let custom_cmd = daemon.config.lock().unwrap().custom_build_cmd.clone();
                    match inspect_project(
                        (!path_str.is_empty()).then_some(path_str),
                        toolchain,
                        custom_cmd.as_deref(),
                    ) {
                        Ok(unified) => {
                            if ext == "uvprojx" || ext == "uvproj" {
                                if let Ok(keil_info) = inspect_uvprojx(p) {
                                    return json_ok(json!({
                                        "kind": "keil",
                                        "project": keil_info,
                                        "unified": unified,
                                    }));
                                }
                            }
                            let kind = unified.kind.clone();
                            json_ok(json!({ "kind": kind, "unified": unified }))
                        }
                        Err(e) => json_err("400 Bad Request", e),
                    }
                }
            }
            Err(e) => json_err("400 Bad Request", e),
        },
        ("POST", "/api/build") => match parse_json_body::<BuildRequest>(body) {
            Ok(req) => match daemon.build(req) {
                Ok(v) => json_ok(v),
                Err(e) => json_err("400 Bad Request", e),
            },
            Err(e) => json_err("400 Bad Request", e),
        },
        ("POST", "/api/flash") => match parse_json_body::<FlashRequest>(body) {
            Ok(req) => match daemon.flash(req) {
                Ok(v) => json_ok(v),
                Err(e) => json_err("400 Bad Request", e),
            },
            Err(e) => json_err("400 Bad Request", e),
        },
        // 更新软件前用：释放硬件并退出，新版本随后接管。
        ("POST", "/api/shutdown") => match daemon.prepare_shutdown() {
            Ok(()) => {
                thread::spawn(|| {
                    // 留出时间把应答发回去。
                    thread::sleep(Duration::from_millis(300));
                    std::process::exit(0);
                });
                json_ok(json!({ "ok": true }))
            }
            Err(e) => json_err("409 Conflict", e),
        },
        ("POST", "/api/target/reset") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let mode = v["mode"].as_str().unwrap_or("normal");
            let over_uart = mode.eq_ignore_ascii_case("normal")
                && daemon.resets_over_uart(v["device_name"].as_str().map(str::trim).filter(|s| !s.is_empty()));
            if over_uart || mode.eq_ignore_ascii_case("uart_rts") {
                let ms = v["ms"].as_u64().unwrap_or(100);
                match daemon.uart_rts_reset(ms) {
                    Ok(()) => json_ok(json!({ "ok": true, "mode": "uart_rts" })),
                    Err(e) => json_err("400 Bad Request", e),
                }
            } else {
                let halt = mode.eq_ignore_ascii_case("halt") || v["halt"].as_bool().unwrap_or(false);
                let reset_mode = v["reset_mode"].as_str().or_else(|| {
                    if mode.eq_ignore_ascii_case("core") || mode.eq_ignore_ascii_case("pin") {
                        Some(mode)
                    } else {
                        None
                    }
                });
                match daemon.target_reset(halt, reset_mode) {
                    Ok(()) => json_ok(json!({
                        "ok": true,
                        "halt": halt,
                        "reset_mode": reset_mode.unwrap_or("normal"),
                    })),
                    Err(e) => json_err("400 Bad Request", e),
                }
            }
        }
        ("POST", "/api/target/halt") => match daemon.target_halt() {
            Ok(()) => json_ok(json!({ "ok": true })),
            Err(e) => json_err("400 Bad Request", e),
        },
        ("POST", "/api/target/go") => match daemon.target_go() {
            Ok(()) => json_ok(json!({ "ok": true })),
            Err(e) => json_err("400 Bad Request", e),
        },
        ("POST", "/api/target/diagnose") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            match daemon.diagnose(v["elf_path"].as_str()) {
                Ok(d) => json_ok(d),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("POST", "/api/session/mark") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let tag = v["tag"].as_str();
            let new_file = v["new_session"].as_bool().unwrap_or(false);
            match daemon.store.mark_session(tag, new_file) {
                Ok(res) => json_ok(res),
                Err(e) => json_err("500 Internal Server Error", e.to_string()),
            }
        }
        ("POST", "/api/target/power") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let action = v["action"].as_str().unwrap_or("cycle");
            match daemon.target_power(action) {
                Ok(res) => json_ok(res),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("POST", "/api/mem/read") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let target = v["address"].as_str().or(v["symbol"].as_str()).unwrap_or("");
            let size = v["size"]
                .as_u64()
                .or_else(|| v["len"].as_u64())
                .unwrap_or(16) as usize;
            let width = v["width"].as_u64().unwrap_or(0) as u32;
            match daemon.read_memory(target, size, width) {
                Ok(res) => json_ok(res),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("POST", "/api/mem/write") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let target = v["address"].as_str().or(v["symbol"].as_str()).unwrap_or("");
            let hex = v["hex"].as_str().unwrap_or("");
            let width = v["width"].as_u64().unwrap_or(0) as u32;
            match daemon.write_memory(target, hex, width) {
                Ok(res) => json_ok(res),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("POST", "/api/symbols") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let cfg = daemon.link_config(Link::Probe);
            let elf_path = v["elf_path"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .or_else(|| daemon.resolve_active_elf_path(&cfg));
            let Some(elf) = elf_path else {
                return json_err("400 Bad Request", "未找到可用的 .axf/.elf 固件以读取符号表");
            };
            let filter = v["filter"].as_str();
            let kind = v["kind"].as_str();
            let limit = v["limit"].as_u64().unwrap_or(100) as usize;
            match list_symbols(&elf, filter, kind, limit) {
                Ok(syms) => json_ok(json!({ "elf_path": elf.display().to_string(), "symbols": syms })),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("POST", "/api/var/read") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let name = v["name"].as_str().unwrap_or("");
            let kind = v["type"].as_str();
            let size = v["size"].as_u64().map(|s| s as usize);
            match daemon.read_variable(name, kind, size) {
                Ok(res) => json_ok(res),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("POST", "/api/var/write") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let name = v["name"].as_str().unwrap_or("");
            let kind = v["type"].as_str();
            let value_str = v["value"].as_str().map(str::to_owned).unwrap_or_else(|| v["value"].to_string());
            match daemon.write_variable(name, kind, &value_str) {
                Ok(res) => json_ok(res),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("POST", "/api/svd/peripherals") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            match daemon.list_svd_peripherals(v["svd_path"].as_str(), v["filter"].as_str()) {
                Ok(res) => json_ok(res),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("POST", "/api/svd/read") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let periph = v["peripheral"].as_str().unwrap_or("");
            match daemon.read_svd_peripheral(
                v["svd_path"].as_str(),
                periph,
                v["register"].as_str(),
                v["include_side_effects"].as_bool().unwrap_or(false),
            ) {
                Ok(res) => json_ok(res),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("POST", "/api/debug/breakpoint") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            match v["action"].as_str().unwrap_or("list") {
                "set" => {
                    let target = v["symbol"].as_str().or(v["address"].as_str()).unwrap_or("");
                    match daemon.resolve_address_or_symbol(target, None).and_then(|addr| {
                        if daemon.use_probe_rs_active() {
                            daemon.probe_rs.set_breakpoint(addr)
                        } else {
                            daemon.jlink.set_breakpoint(addr)
                        }
                    }) {
                        Ok(bp) => json_ok(json!({ "ok": true, "breakpoint": bp })),
                        Err(e) => json_err("400 Bad Request", e),
                    }
                }
                "clear" => {
                    let by_target = v["symbol"]
                        .as_str()
                        .or(v["address"].as_str())
                        .map(|t| daemon.resolve_address_or_symbol(t, None))
                        .transpose();
                    let handle = v["handle"].as_i64().map(|h| h as i32);
                    let cleared = by_target.and_then(|addr| {
                        let handle = match addr {
                            None => handle,
                            Some(addr) => {
                                let bp = daemon.list_breakpoints()?.into_iter().find(|b| b.addr_u32 == addr);
                                Some(bp.ok_or_else(|| format!("0x{addr:08X} 处没有断点"))?.handle)
                            }
                        };
                        if daemon.use_probe_rs_active() {
                            daemon.probe_rs.clear_breakpoint(handle)
                        } else {
                            daemon.jlink.clear_breakpoint(handle)
                        }
                    });
                    match cleared {
                        Ok(cleared) => json_ok(json!({ "ok": true, "cleared": cleared })),
                        Err(e) => json_err("400 Bad Request", e),
                    }
                }
                _ => match daemon.list_breakpoints() {
                    Ok(bps) => json_ok(json!({ "breakpoints": bps })),
                    Err(e) => json_err("400 Bad Request", e),
                },
            }
        }
        ("POST", "/api/debug/watchpoint") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            match v["action"].as_str().unwrap_or("list") {
                "set" => {
                    let target = v["symbol"].as_str().or(v["address"].as_str()).unwrap_or("");
                    let access = v["access"].as_str().unwrap_or("write");
                    let size = v["size"].as_u64().unwrap_or(4) as u32;
                    match daemon
                        .resolve_address_or_symbol(target, None)
                        .and_then(|addr| {
                            if daemon.use_probe_rs_active() {
                                daemon.probe_rs.set_watchpoint(addr, access, size)
                            } else {
                                daemon.jlink.set_watchpoint(addr, access, size)
                            }
                        })
                    {
                        Ok(wp) => json_ok(json!({ "ok": true, "watchpoint": wp })),
                        Err(e) => json_err("400 Bad Request", e),
                    }
                }
                "clear" => {
                    let slot = v["slot"].as_u64().map(|s| s as u32);
                    let res = if daemon.use_probe_rs_active() {
                        daemon.probe_rs.clear_watchpoint(slot)
                    } else {
                        daemon.jlink.clear_watchpoint(slot)
                    };
                    match res {
                        Ok(cleared) => json_ok(json!({ "ok": true, "cleared": cleared })),
                        Err(e) => json_err("400 Bad Request", e),
                    }
                }
                _ => match if daemon.use_probe_rs_active() {
                    daemon.probe_rs.list_watchpoints()
                } else {
                    daemon.jlink.list_watchpoints()
                } {
                    Ok(wps) => json_ok(json!({ "watchpoints": wps })),
                    Err(e) => json_err("400 Bad Request", e),
                },
            }
        }
        ("POST", "/api/debug/step") => {
            let cfg = daemon.link_config(Link::Probe);
            let elf = daemon.resolve_active_elf_path(&cfg);
            let res = if daemon.use_probe_rs_active() {
                if let Some(ref ep) = elf {
                    if let Ok(sym) = ElfSymbolizer::load(ep) {
                        daemon.probe_rs.set_elf_symbolizer(Some(sym));
                    }
                }
                daemon.probe_rs.step()
            } else {
                daemon.jlink.step(elf)
            };
            match res {
                Ok(res) => json_ok(serde_json::to_value(&res).unwrap_or(Value::Null)),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("POST", "/api/debug/wait_halt") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let timeout_ms = v["timeout_ms"].as_u64().unwrap_or(10_000);
            let cfg = daemon.link_config(Link::Probe);
            let elf = daemon.resolve_active_elf_path(&cfg);
            let res = if daemon.use_probe_rs_active() {
                if let Some(ref ep) = elf {
                    if let Ok(sym) = ElfSymbolizer::load(ep) {
                        daemon.probe_rs.set_elf_symbolizer(Some(sym));
                    }
                }
                daemon.probe_rs.wait_for_halt(timeout_ms)
            } else {
                daemon.jlink.wait_for_halt(timeout_ms, elf)
            };
            match res {
                Ok(res) => json_ok(serde_json::to_value(&res).unwrap_or(Value::Null)),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("POST", "/api/swo") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            if daemon.use_probe_rs_active() {
                return json_err("400 Bad Request", "SWO 采集目前仅支持 J-Link；ST-Link / CMSIS-DAP 请使用 RTT 或串口日志");
            }
            match v["action"].as_str().unwrap_or("start") {
                "stop" => {
                    let mask = v["port_mask"].as_u64().unwrap_or(0) as u32;
                    match daemon.jlink.stop_swo(mask) {
                        Ok(()) => json_ok(json!({ "ok": true, "swo_active": false })),
                        Err(e) => json_err("400 Bad Request", e),
                    }
                }
                _ => {
                    let cpu_hz = v["cpu_freq_hz"].as_u64().unwrap_or(0) as u32;
                    let swo_hz = v["swo_freq_hz"].as_u64().unwrap_or(0) as u32;
                    let mask = v["port_mask"].as_u64().unwrap_or(1) as u32;
                    match daemon.jlink.start_swo(cpu_hz, swo_hz, mask) {
                        Ok(()) => json_ok(json!({ "ok": true, "swo_active": true, "port_mask": mask })),
                        Err(e) => json_err("400 Bad Request", e),
                    }
                }
            }
        }
        _ => ("404 Not Found", "text/plain", b"Not found".to_vec()),
    }
}

pub fn http_request(
    method: &str,
    path_and_query: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> io::Result<Value> {
    let mut conn =
        TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, PORT).into(), Duration::from_secs(1))?;
    conn.set_read_timeout(Some(timeout))?;
    conn.set_write_timeout(Some(Duration::from_secs(2)))?;

    let payload = match body {
        Some(v) => serde_json::to_vec(v)?,
        None => Vec::new(),
    };

    if method == "GET" {
        write!(
            conn,
            "GET {path_and_query} HTTP/1.0\r\nHost: 127.0.0.1:{PORT}\r\n\r\n"
        )?;
    } else {
        let token = http_auth::load_token()?;
        write!(
            conn,
            "{method} {path_and_query} HTTP/1.0\r\nHost: 127.0.0.1:{PORT}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            payload.len()
        )?;
        conn.write_all(&payload)?;
    }

    let mut response = String::new();
    conn.take(24 << 20).read_to_string(&mut response)?;
    let (header, resp_body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| io::Error::other("invalid HTTP response"))?;
    let val: Value = serde_json::from_str(resp_body)
        .map_err(|_| io::Error::other(format!("HTTP error: {header} {resp_body}")))?;
    if !header.starts_with("HTTP/1.0 200 ") && !header.starts_with("HTTP/1.1 200 ") {
        let err_msg = val["error"]
            .as_str()
            .unwrap_or("capture service error")
            .to_owned();
        return Err(io::Error::other(err_msg));
    }
    Ok(val)
}

pub fn fetch(after: u64) -> io::Result<Value> {
    http_request("GET", &format!("/api/logs?after={after}"), None, Duration::from_secs(2))
}

pub fn daemon_is_ready(timeout: Duration) -> io::Result<bool> {
    match http_request("GET", "/api/status", None, timeout) {
        Ok(status) if status["http_auth"].as_u64() == Some(1) => {
            // 更新后旧服务可能还在运行。空闲时让它退出，由调用者启动新版；正在编译或烧录时先沿用。
            let outdated = status["version"].as_str().is_none_or(|v| update::is_newer(update::VERSION, v));
            if outdated && status["job"].is_null() {
                stop_daemon()?;
                return Ok(false);
            }
            Ok(true)
        }
        Ok(_) => Err(io::Error::other("本机仍在运行旧版采集服务，请关闭旧版后重试")),
        Err(_) => Ok(false),
    }
}

/// 让后台采集服务退出，并等它真正停下。没有在运行时直接返回。
pub fn stop_daemon() -> io::Result<()> {
    let running = || TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, PORT).into(), Duration::from_millis(300)).is_ok();
    if !running() {
        return Ok(());
    }
    if let Err(e) = http_request("POST", "/api/shutdown", Some(&json!({})), Duration::from_secs(10)) {
        let status = http_request("GET", "/api/status", None, Duration::from_secs(3)).unwrap_or_default();
        if !status["version"].is_null() {
            return Err(e);
        }
        // 0.0.3 及更早的服务没有退出接口，只能结束进程；不能结束自己（MCP 也是这个程序）。
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let _ = std::process::Command::new("taskkill")
                .args(["/F", "/FI", "IMAGENAME eq trace-capture.exe", "/FI"])
                .arg(format!("PID ne {}", std::process::id()))
                .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                .output();
        }
    }
    for _ in 0..30 {
        if !running() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(io::Error::other("旧的后台采集服务没有退出，请在任务管理器里结束 trace-capture.exe 后重试"))
}

pub fn ensure_daemon_running() -> io::Result<()> {
    if daemon_is_ready(Duration::from_millis(600))? {
        return Ok(());
    }
    let exe = std::env::current_exe()?;
    let sibling = exe.with_file_name("trace-capture.exe");
    let use_self_as_capture = exe
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("trace-capture.exe"));
    let (target, extra_capture_flag) = if use_self_as_capture {
        (exe, false)
    } else if sibling.is_file() {
        (sibling, false)
    } else {
        (exe, true)
    };
    let mut cmd = std::process::Command::new(&target);
    if extra_capture_flag {
        cmd.arg("--capture");
    }
    cmd.arg("--serve")
        .arg("--out")
        .arg(default_recordings_dir())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.spawn().map_err(|e| {
        io::Error::other(format!(
            "无法启动后台采集服务 ({}): {e}",
            target.display()
        ))
    })?;

    for _ in 0..30 {
        if daemon_is_ready(Duration::from_millis(300))? {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(io::Error::other("后台采集服务启动超时"))
}

fn usage() -> &'static str {
    "trace-capture --check | --mcp | --serve | --demo | --browser-url | [--device STM32...] [--serial SN] [--rtt PORT] [--uart COM3] [--baud 115200] [--out DIR] [--config FILE]"
}

pub fn run(args: &[String]) -> io::Result<()> {
    if args == ["--mcp"] {
        return mcp::serve();
    }
    if args == ["--browser-url"] {
        ensure_daemon_running()?;
        let token = http_auth::load_token()?;
        println!("http://127.0.0.1:{PORT}/#access={token}");
        return Ok(());
    }
    if args == ["--check"] {
        let cfg = load_config(None);
        let env = discover_environment(cfg.jlink_dir.as_deref(), cfg.uv4_path.as_deref());
        let dll_res = jlink::list_probes(cfg.jlink_dir.as_deref());
        let prs = list_probe_rs_probes(&env.usb_probes);
        let merged = merge_probe_lists(dll_res.as_deref().unwrap_or(&[]), &prs, &env.usb_probes);
        let out = json!({
            "config_path": default_config_path().display().to_string(),
            "environment": env,
            "probes": merged,
            "probes_error": dll_res.err(),
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return Ok(());
    }
    if args.iter().any(|s| s == "--help" || s == "-h") {
        println!("{}", usage());
        return Ok(());
    }

    let mut serve_only = args.is_empty();
    let mut demo = false;
    let mut rtt_telnet: Option<u16> = None;
    let mut device: Option<String> = None;
    let mut serial: Option<u32> = None;
    let mut rtt_addr: Option<String> = None;
    let mut uart_port: Option<String> = None;
    let mut baud = 115200u32;
    let mut out = PathBuf::from("recordings");
    let mut config_path: Option<PathBuf> = None;

    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--serve" => serve_only = true,
            "--demo" => demo = true,
            _ => {
                let value = iter.next().ok_or_else(|| io::Error::other(usage()))?;
                match flag.as_str() {
                    "--rtt" => {
                        rtt_telnet = Some(
                            value
                                .parse::<u16>()
                                .ok()
                                .filter(|n| *n > 0)
                                .ok_or_else(|| io::Error::other("invalid RTT port"))?,
                        )
                    }
                    "--device" => device = Some(value.clone()),
                    "--serial" => {
                        serial = Some(
                            value
                                .parse::<u32>()
                                .map_err(|_| io::Error::other("invalid J-Link serial"))?,
                        )
                    }
                    "--rtt-addr" => rtt_addr = Some(value.clone()),
                    "--uart" => {
                        uart_port = Some(validate_com_name(value).map_err(io::Error::other)?);
                    }
                    "--baud" => {
                        baud = value
                            .parse::<u32>()
                            .ok()
                            .filter(|n| *n > 0)
                            .ok_or_else(|| io::Error::other("invalid baud rate"))?
                    }
                    "--out" => out = PathBuf::from(value),
                    "--config" => config_path = Some(PathBuf::from(value)),
                    _ => return Err(io::Error::other(usage())),
                }
            }
        }
    }

    if demo && (rtt_telnet.is_some() || device.is_some() || uart_port.is_some()) {
        return Err(io::Error::other(usage()));
    }

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, PORT))?;
    let http_token: Arc<str> = http_auth::load_or_create_token()?.into();
    let label = if demo {
        "模拟采集"
    } else if serve_only && device.is_none() && rtt_telnet.is_none() && uart_port.is_none() {
        "工作台待命"
    } else {
        "硬件采集"
    };
    let daemon = Daemon::start(out, config_path, label)?;

    if demo {
        spawn_demo_feeder(daemon.clone());
    } else if device.is_some() || rtt_telnet.is_some() || uart_port.is_some() {
        let mode = if device.is_some() {
            "direct"
        } else {
            "telnet"
        };
        let req = ConnectRequest {
            rtt_mode: Some(mode.into()),
            serial_number: serial,
            device,
            rtt_address: rtt_addr,
            rtt_telnet_port: rtt_telnet,
            uart_port,
            uart_baud: Some(baud),
            ..Default::default()
        };
        if let Err(err) = daemon.connect(req) {
            eprintln!("初始连接失败（服务将继续运行以便后续重连/配置）：{err}");
        }
    }

    println!(
        "ProbeDock    http://127.0.0.1:{PORT}\n{}\nCtrl+C to stop.",
        daemon.store.meta()["file"].as_str().unwrap_or("")
    );

    for conn in listener.incoming().flatten() {
        let d = daemon.clone();
        let token = http_token.clone();
        thread::spawn(move || {
            let _ = handle_http(conn, &d, &token);
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_next_offset_and_session_cursor_do_not_skip_logs() {
        let dir = std::env::temp_dir().join(format!("probedock-page-{}-{}", std::process::id(), now_ms()));
        let store = SessionStore::new(dir.clone(), "pagination").unwrap();
        let first_session = store.meta()["session"].as_str().unwrap().to_owned();
        let text = "x".repeat(4096);
        for _ in 0..400 {
            store.push("UART".into(), None, None, text.clone(), false);
        }
        let file = format!("{first_session}.jsonl");
        let first = store.read_session_file(&file, 0, 300, None, None).unwrap();
        let next = first["next_offset"].as_u64().unwrap() as usize;
        assert_eq!(next, 192);
        let second = store.read_session_file(&file, next, 300, None, None).unwrap();
        assert_eq!(second["rows"][0]["id"], 193);
        assert_eq!(second["next_offset"], 384);
        let last = store.read_session_file(&file, 384, 300, None, None).unwrap();
        assert_eq!(last["rows"].as_array().unwrap().len(), 16);
        assert!(last["next_offset"].is_null());

        thread::sleep(Duration::from_millis(2));
        store.mark_session(None, true).unwrap();
        for _ in 0..25 {
            store.push("UART".into(), None, None, "next".into(), false);
        }
        let query = LogQuery {
            after: 20,
            session: Some(first_session),
            ..Default::default()
        };
        let page = store.query_page(&query);
        assert_eq!(page["rows"][0]["id"], 1);
        drop(store);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_write_failure_leaves_live_config_and_framing_unchanged() {
        let dir = std::env::temp_dir().join(format!("probedock-settings-{}-{}", std::process::id(), now_ms()));
        let config_path = dir.join("config.json");
        fs::create_dir_all(&config_path).unwrap();
        let daemon = Daemon::start(dir.join("recordings"), Some(config_path.clone()), "settings test").unwrap();
        assert!(daemon.set_framing(Some("raw"), Some("raw")).is_err());
        let before = daemon.config.lock().unwrap().clone();
        assert_eq!(before.rtt_framing, "line");
        assert_eq!(before.uart_framing, "line");
        assert!(!daemon.rtt_raw_framing.load(Ordering::Relaxed));
        fs::remove_dir(&config_path).unwrap();
        daemon.set_framing(Some("raw"), Some("raw")).unwrap();
        daemon.set_framing(Some("line"), None).unwrap();
        let saved = load_config(Some(&config_path));
        assert_eq!(saved.rtt_framing, "line");
        assert_eq!(saved.uart_framing, "raw");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_backfill_and_wait_for_log_work() {
        let dir = std::env::temp_dir().join(format!("tracebench_store_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = SessionStore::new(dir.clone(), "test").unwrap();

        for i in 1..=(RETAIN + 25) {
            store.push("RTT".into(), Some(0), None, format!("msg #{i}"), false);
        }

        // First row in RAM should be 26, but querying after=0 must read from disk JSONL!
        let page = store.query_page(&LogQuery {
            after: 0,
            limit: 10,
            ..Default::default()
        });
        assert_eq!(page["first"], 26);
        assert_eq!(page["from_disk"], true);
        let rows = page["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 10);
        assert_eq!(rows[0]["id"], 1);

        // Test regex wait matching existing row after cursor.
        let hit = store
            .wait_for_match(4010, r"msg #402\d", true, Some("RTT"), None, 500)
            .unwrap();
        assert_eq!(hit["matched"], true);
        assert_eq!(hit["matched_row"]["id"], 4020);

        // Test disk backfill inside wait_for_match when cursor < first_mem.
        let disk_hit = store
            .wait_for_match(0, "msg #5", false, Some("RTT"), None, 500)
            .unwrap();
        assert_eq!(disk_hit["matched"], true);
        assert_eq!(disk_hit["from_disk"], true);
        assert_eq!(disk_hit["matched_row"]["id"], 5);

        // Query raw ANSI preservation when include_raw is enabled.
        let raw_row = store.push(
            "RTT".into(),
            Some(0),
            None,
            "\x1b[31mFAULT\x1b[0m here".into(),
            false,
        );
        assert_eq!(raw_row.text, "FAULT here");
        let with_raw = store.query_page(&LogQuery {
            after: raw_row.id - 1,
            limit: 5,
            include_raw: true,
            ..Default::default()
        });
        assert_eq!(
            with_raw["rows"].as_array().unwrap()[0]["raw"],
            "\x1b[31mFAULT\x1b[0m here"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn connect_prevalidates_before_mutation() {
        let dir = std::env::temp_dir().join(format!("tracebench_daemon_test_{}", std::process::id()));
        let cfg_path = dir.join("config.json");
        let _ = fs::remove_dir_all(&dir);
        let d = Daemon::start(dir.clone(), Some(cfg_path), "unit").unwrap();
        let err = d
            .connect(ConnectRequest {
                rtt_mode: Some("direct".into()),
                device: Some("STM32F407ZGT6".into()),
                rtt_address: Some("NOT_HEX".into()),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err.contains("无效"), "unexpected err: {err}");
        let err_uart = d
            .connect(ConnectRequest {
                rtt_mode: Some("none".into()),
                uart_port: Some("BADPORT".into()),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err_uart.contains("COM"), "unexpected uart err: {err_uart}");

        // Independent connect_uart / disconnect_uart & connect_jlink must validate independently.
        let err_cu = d
            .connect_uart(ConnectRequest {
                uart_port: Some("COM254".into()),
                ..Default::default()
            })
            .unwrap_err();
        assert!(!err_cu.is_empty());
        let st_u = d.disconnect_uart();
        assert_eq!(st_u["uart"]["active"], false);

        let err_cj = d
            .connect_jlink(ConnectRequest {
                device: None,
                rtt_mode: Some("direct".into()),
                ..Default::default()
            })
            .unwrap_err();
        assert!(err_cj.contains("芯片型号"), "unexpected jlink err: {err_cj}");
        let st_j = d.disconnect_jlink();
        assert_eq!(st_j["jlink"]["connected"], false);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_hex_addr_and_bytes() {
        assert_eq!(parse_hex_addr("0x20000400").unwrap(), 0x2000_0400);
        assert_eq!(parse_hex_addr("1024").unwrap(), 1024);
        assert_eq!(
            parse_hex_bytes("0xAA 55, 0D 0A").unwrap(),
            vec![0xAA, 0x55, 0x0D, 0x0A]
        );
    }

    #[test]
    fn expect_logs_sequences_and_fail_fast_work() {
        let dir = std::env::temp_dir().join(format!("tracebench_expect_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = SessionStore::new(dir.clone(), "expect").unwrap();
        store.push("RTT".into(), Some(0), None, "boot stage 1".into(), false);
        store.push("UART".into(), None, None, "peripheral init ok".into(), false);
        store.push("RTT".into(), Some(0), None, "ready for commands".into(), false);

        let seq_ok = store
            .expect_logs(
                &["boot stage 1".into(), "peripheral init".into(), "ready for".into()],
                &["HardFault".into()],
                0,
                false,
                None,
                None,
                300,
            )
            .unwrap();
        assert_eq!(seq_ok["matched"], true);
        assert_eq!(seq_ok["matched_steps"].as_array().unwrap().len(), 3);

        // Now simulate a fault during a run and verify fail-fast aborts before timeout!
        let last_id = seq_ok["last"].as_u64().unwrap();
        store.push("RTT".into(), Some(0), None, "step 1 ok".into(), false);
        store.push("RTT".into(), Some(0), None, "HardFault @ 0x08001234".into(), false);

        let aborted = store
            .expect_logs(
                &["step 1 ok".into(), "never arrived".into()],
                &["HardFault".into(), "ASSERT".into()],
                last_id,
                false,
                None,
                None,
                5000,
            )
            .unwrap();
        assert_eq!(aborted["matched"], false);
        assert_eq!(aborted["failed"], true);
        assert_eq!(aborted["fail_pattern"], "HardFault");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn summarizes_templates_compares_epochs_and_detects_reset_loops() {
        let dir = std::env::temp_dir().join(format!("tracebench_sum_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = SessionStore::new(dir.clone(), "sum").unwrap();
        for i in 0..10 {
            store.push("RTT".into(), Some(0), None, format!("tick={i} vref=330{i}mV"), false);
        }
        store.push("SYS".into(), None, None, "reset 1".into(), true);
        store.push("RTT".into(), Some(0), None, "ERROR flash crc 0xDEADBEEF".into(), false);

        let sum = store.summarize_logs(None, None, 100);
        assert!(sum["top_templates"].as_array().unwrap()[0]["count"].as_u64().unwrap() >= 10);
        assert_eq!(sum["errors"].as_array().unwrap().len(), 1);
        assert_eq!(
            normalize_log_template("USART1 rx=-12.5C vref=3301mV 0x2000"),
            "USART1 rx=<NUM>C vref=<NUM>mV <HEX>"
        );

        let diff = store.compare_epochs(1, 2, None);
        assert_eq!(diff["count_a"], 10);
        assert_eq!(diff["count_b"], 2);
        assert!(!diff["added_in_b"].as_array().unwrap().is_empty());

        // 上位机连续复位/烧录是正常调试动作，不算重启循环。
        for n in 2..=8 {
            store.push("SYS".into(), None, None, format!("reset #{n}"), true);
            store.push("RTT".into(), Some(0), None, format!("Booting app v1.{n}"), false);
        }
        assert_eq!(store.meta()["reset_loop_detected"], false);
        assert_eq!(store.meta()["device_reset_count"], 0);
        // 没有上位机动作却反复出现启动横幅，才是设备在自行重启。
        for n in 0..3 {
            store.push("RTT".into(), Some(0), None, format!("Booting app v1.{n}"), false);
        }
        assert_eq!(store.meta()["reset_loop_detected"], true);
        assert!(store.meta()["device_reset_count"].as_u64().unwrap() >= 1);
        store.push("RTT".into(), Some(0), None, "tail".into(), false);

        let tail_page = store.query_page(&LogQuery {
            tail: Some(2),
            compact: true,
            ..Default::default()
        });
        assert_eq!(tail_page["rows"].as_array().unwrap().len(), 2);
        assert_eq!(tail_page["compact_lines"].as_array().unwrap().len(), 2);

        let sessions = store.list_sessions().unwrap();
        let list = sessions["sessions"].as_array().unwrap();
        assert_eq!(list.len(), 1);
        let fname = list[0]["file"].as_str().unwrap();

        let page1 = store.read_session_file(fname, 0, 5, Some("RTT"), None).unwrap();
        assert_eq!(page1["rows"].as_array().unwrap().len(), 5);
        assert_eq!(page1["has_more"], true);

        let traversal_err = store
            .read_session_file("../config.json", 0, 10, None, None)
            .unwrap_err();
        assert!(traversal_err.contains("非法") || traversal_err.contains("禁止"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tx_rx_direction_tags_and_replay_transport_filters_work() {
        let dir = std::env::temp_dir().join(format!("tracebench_dir_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = SessionStore::new(dir.clone(), "dir").unwrap();

        let tx_uart = store.push_with_direction(
            "SYS".into(),
            Some("tx".into()),
            None,
            Some("UART".into()),
            "TX UART: HEX F4 00 00 00 00 00 00 C8  | ........".into(),
            false,
        );
        let rx_uart = store.push(
            "UART".into(),
            None,
            Some("COM3".into()),
            "HEX F4 01 09 00 00 00 00 33  | .......3".into(),
            false,
        );
        let tx_rtt = store.push_with_direction(
            "SYS".into(),
            Some("tx".into()),
            Some(0),
            Some("RTT#0".into()),
            "TX RTT#0: help".into(),
            false,
        );
        let rx_rtt = store.push("RTT".into(), Some(0), Some("Terminal".into()), "ok".into(), false);

        assert_eq!(tx_uart.direction.as_deref(), Some("tx"));
        assert_eq!(rx_uart.direction.as_deref(), Some("rx"));
        assert_eq!(tx_rtt.direction.as_deref(), Some("tx"));
        assert_eq!(rx_rtt.direction.as_deref(), Some("rx"));

        let page = store.query_page(&LogQuery {
            tail: Some(10),
            compact: true,
            ..Default::default()
        });
        let lines: Vec<String> = page["compact_lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        assert!(lines[0].contains("[#1 UART TX]"));
        assert!(lines[1].contains("[#2 UART RX]"));
        assert!(lines[2].contains("[#3 RTT#0 TX]"));
        assert!(lines[3].contains("[#4 RTT#0 RX]"));

        // `expect_logs` with source="UART" must still only match device RX rows, not host TX echoes
        let rx_only = store
            .expect_logs(&["F4".into()], &[], 0, false, Some("UART"), None, 200)
            .unwrap();
        assert_eq!(rx_only["matched_row"]["id"], rx_uart.id);

        let sessions = store.list_sessions().unwrap();
        let fname = sessions["sessions"][0]["file"].as_str().unwrap();
        let replay_uart = store.read_session_file(fname, 0, 20, Some("UART"), None).unwrap();
        assert_eq!(replay_uart["rows"].as_array().unwrap().len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    fn temp_store(tag: &str) -> (PathBuf, SessionStore) {
        let dir = std::env::temp_dir().join(format!("probedock-{tag}-{}-{}", std::process::id(), now_ms()));
        let store = SessionStore::new(dir.clone(), tag).unwrap();
        (dir, store)
    }

    fn rtt(store: &SessionStore, text: &str) -> Row {
        store.push("RTT".into(), Some(0), None, text.into(), false)
    }

    #[test]
    fn assertions_default_to_logs_after_latest_host_action() {
        let (dir, store) = temp_store("anchor");
        rtt(&store, "self-test PASS");
        store.mark_action(); // 发送命令 / 复位 / 烧录之前
        let after = store.resolve_after(None, None);
        store.push_with_direction("SYS".into(), Some("tx".into()), Some(0), None, "TX RTT#0: PASS?".into(), false);
        let pats = ["PASS".to_owned()];
        let stale = store.expect_logs(&pats, &[], after, false, None, None, 60).unwrap();
        assert_eq!(stale["timed_out"], true, "旧日志和自己发送的内容都不能算通过: {stale}");
        let fresh = rtt(&store, "self-test PASS");
        let hit = store.expect_logs(&pats, &[], after, false, None, None, 60).unwrap();
        assert_eq!(hit["matched_row"]["id"], fresh.id);
        assert_eq!(store.wait_for_match(after, "PASS", false, None, None, 60).unwrap()["matched_row"]["id"], fresh.id);
        // 显式游标优先；来自旧会话的游标在新会话中从头匹配。
        assert_eq!(store.resolve_after(Some(0), None), 0);
        assert_eq!(store.resolve_after(Some(99), Some("old-session")), 0);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn detects_device_resets_from_core_flag_and_custom_banner() {
        let (dir, store) = temp_store("devreset");
        assert!(store.set_boot_banner(Some("(")).is_err());
        store.set_boot_banner(Some("^ACME FW")).unwrap();
        rtt(&store, "ACME FW 1.0");
        rtt(&store, "Booting is ignored by custom rule");
        rtt(&store, "Booting is ignored by custom rule");
        assert_eq!(store.meta()["device_reset_count"], 0);
        rtt(&store, "ACME FW 1.0");
        store.note_core_reset(); // 同一次重启的第二个信号
        assert_eq!(store.meta()["device_reset_count"], 1);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rows_carry_their_device_and_resets_are_counted_per_device() {
        let (dir, store) = temp_store("perdev");
        assert_eq!(rtt(&store, "single device").device, None);
        store.set_link_device(Link::Probe, Some("STM32".into()));
        store.set_link_device(Link::Uart, Some("主控 ESP32".into()));
        let uart = |text: &str| store.push("UART".into(), None, None, text.into(), false);

        assert_eq!(rtt(&store, "adc=1").device.as_deref(), Some("STM32"));
        assert_eq!(uart("wifi up").device.as_deref(), Some("主控 ESP32"));
        let tx = store.push_with_direction("SYS".into(), Some("tx".into()), None, Some("UART".into()), "TX".into(), false);
        assert_eq!(tx.device.as_deref(), Some("主控 ESP32"), "发送记录归属所发往的链路");

        // ESP32 反复重启：提示点名 ESP32，STM32 不受牵连。
        uart("rst:0x1 (POWERON),boot:0x8 (SPI_FAST_FLASH_BOOT)");
        uart("rst:0x5 (DSLEEP),boot:0x8 (SPI_FAST_FLASH_BOOT)");
        assert_eq!(store.meta()["device_reset_count"], 0, "上电和深度睡眠唤醒不算自行重启");
        uart("rst:0x7 (TG0WDT_SYS_RST),boot:0x8 (SPI_FAST_FLASH_BOOT)");
        assert_eq!(store.meta()["device_reset_count"], 1, "第一次看门狗重启就要报告");
        for _ in 0..3 {
            uart("rst:0x8 (TG1WDT_SYS_RST),boot:0x8 (SPI_FAST_FLASH_BOOT)");
        }
        let meta = store.meta();
        assert_eq!(meta["reset_loop_devices"], json!(["主控 ESP32"]), "{meta}");
        let page = store.query_page(&LogQuery { limit: 100, source: Some("SYS".into()), ..Default::default() });
        let alerts: Vec<_> = page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["text"].as_str().unwrap().contains("自行重启"))
            .collect();
        assert!(!alerts.is_empty());
        assert!(alerts.iter().all(|r| r["device"] == "主控 ESP32" && r["text"].as_str().unwrap().contains("「主控 ESP32」")));

        // 复位 STM32 不清除 ESP32 的重启循环状态；复位 ESP32 才清除。
        store.push_device_event(Some("STM32".into()), "reset".into(), true);
        assert_eq!(store.meta()["reset_loop_devices"], json!(["主控 ESP32"]));
        store.push_device_event(Some("主控 ESP32".into()), "reset".into(), true);
        assert_eq!(store.meta()["reset_loop_devices"], json!([]));

        // 按设备筛选日志与断言。
        let only = store.query_page(&LogQuery { limit: 100, device: Some("stm32".into()), ..Default::default() });
        let texts: Vec<_> = only["rows"].as_array().unwrap().iter().map(|r| r["text"].as_str().unwrap()).collect();
        assert!(texts.contains(&"adc=1") && !texts.contains(&"wifi up"), "{texts:?}");
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn requests_for_a_device_never_touch_another_devices_link() {
        let (dir, d) = test_daemon("route");
        let manage = |action: &str, name: &str, current: Option<&str>| {
            d.manage_devices(DeviceRequest {
                action: action.into(),
                name: name.into(),
                current_name: current.map(Into::into),
                ..Default::default()
            })
        };
        manage("add", "ESP32", Some("STM32")).unwrap();
        d.save_settings(|c| c.device = Some("ESP32-S3".into())).unwrap();
        let body = |v: Value| serde_json::to_vec(&v).unwrap();
        let route = |path: &str, v: Value| d.route_to_device(path, &body(v));

        // 没带设备名：保持原有行为。带了不存在的名字：直接报错。
        assert!(route("/api/mem/read", json!({})).is_ok());
        assert!(route("/api/mem/read", json!({"device_name":"GD32"})).is_err());

        d.store.set_link_device(Link::Probe, Some("STM32".into()));
        assert!(route("/api/mem/write", json!({"device_name":"stm32"})).is_ok());
        let err = route("/api/mem/write", json!({"device_name":"ESP32"})).unwrap_err();
        assert!(err.contains("STM32") && err.contains("ESP32"), "{err}");
        // ESP32 的普通复位走串口；串口还没连接时不能落到 STM32 的探针上。
        assert!(route("/api/target/reset", json!({"device_name":"ESP32","mode":"normal"})).unwrap_err().contains("串口"));
        d.store.set_link_device(Link::Uart, Some("ESP32".into()));
        assert!(route("/api/target/reset", json!({"device_name":"ESP32","mode":"normal"})).is_ok());
        assert!(route("/api/send", json!({"device_name":"STM32","target":"uart"})).is_err());

        // 编译、烧录、连接会先切换设备，各自的设置保持不变。
        route("/api/build", json!({"device_name":"STM32"})).unwrap();
        assert!(d.config.lock().unwrap().is_active("STM32"));
        assert_ne!(d.config.lock().unwrap().device.as_deref(), Some("ESP32-S3"));
        route("/api/flash", json!({"device_name":"ESP32"})).unwrap();
        assert_eq!(d.config.lock().unwrap().device.as_deref(), Some("ESP32-S3"));

        // 当前是 ESP32，但探针连着 STM32：探针链路仍使用 STM32 的配置。
        assert_ne!(d.link_config(Link::Probe).device.as_deref(), Some("ESP32-S3"));
        assert_eq!(d.link_config(Link::Uart).device.as_deref(), Some("ESP32-S3"));
        assert_eq!(d.held_by_other(Link::Probe, &d.config.lock().unwrap().clone()).as_deref(), Some("STM32"));

        manage("remove", "STM32", None).unwrap();
        assert_eq!(d.store.link_device(Link::Probe), None);
        drop(d);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "probe-rs-backend")]
    #[test]
    fn unflashable_chip_is_refused_before_touching_the_probe() {
        let (dir, d) = test_daemon("refuse");
        let fw = dir.join("fw.bin");
        fs::write(&fw, [0u8; 64]).unwrap();
        let flash = |device: &str| {
            let body = json!({"firmware_path": fw, "device": device, "probe_backend": "probe_rs", "unlock_protection": true});
            d.flash(serde_json::from_value(body).unwrap()).unwrap_err()
        };
        assert!(flash("STM32U3C5ZI").contains("换接 J-Link"));
        // 能烧录的型号会继续往下走，停在没有接调试器这一步。
        assert!(!flash("STM32H563ZI").contains("换接 J-Link"));
        drop(d);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn capabilities_follow_each_devices_chip_and_link() {
        let (dir, d) = test_daemon("caps");
        d.save_settings(|c| c.device = Some("STM32H563ZI".into())).unwrap();
        assert!(d.capabilities(Some("x")).is_err(), "没有启用多设备时不能按名称查");
        assert_eq!(d.capabilities(None).unwrap()["devices"][0]["family"], "STM32H5");
        d.manage_devices(DeviceRequest {
            action: "add".into(),
            name: "S3".into(),
            current_name: Some("H563".into()),
            ..Default::default()
        })
        .unwrap();
        d.save_settings(|c| c.device = Some("ESP32-S3".into())).unwrap();
        d.store.set_link_device(Link::Uart, Some("S3".into()));

        let all = d.capabilities(None).unwrap();
        let fam: Vec<_> = all["devices"].as_array().unwrap().iter().map(|x| (x["name"].clone(), x["family"].clone())).collect();
        assert_eq!(fam, [(json!("H563"), json!("STM32H5")), (json!("S3"), json!("ESP32"))]);
        assert!(all.to_string().contains("两颗芯片通信联调"));
        assert_eq!(d.capabilities(Some("h563")).unwrap()["devices"].as_array().unwrap().len(), 1);

        let refuse = |path: &str, v: Value| d.refuse_unsupported(path, &serde_json::to_vec(&v).unwrap());
        // 当前设备是 S3：说明怎么接上调试器或改用什么，而不是只说“没有连接探针”。
        let msg = refuse("/api/mem/read", json!({})).unwrap();
        assert!(msg.contains(if probe::can_debug_esp("esp32s3") { "attach_debugger" } else { "ESP_LOG" }), "{msg}");
        assert!(refuse("/api/mem/read", json!({"device_name":"H563"})).is_none());
        // 探针连着 H563 时，不带设备名的请求针对 H563，不应按 S3 拦截。
        d.store.set_link_device(Link::Probe, Some("H563".into()));
        assert!(refuse("/api/mem/read", json!({})).is_none());
        assert!(refuse("/api/debug/step", json!({"device_name":"S3"})).is_some());
        drop(d);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn esp32_crash_lines_are_recognized() {
        for line in [
            "Backtrace: 0x42008b44:0x3fc99a40 0x40375ad5:0x3fc99a60",
            "PC      : 0x42008b44  PS      : 0x00060530  A0      : 0x8200a1b4",
            "MEPC    : 0x42007c1a  RA      : 0x42007c0e",
        ] {
            assert!(is_crash_or_assert_line(line), "{line}");
        }
        assert!(!is_crash_or_assert_line("I (58) app: PC link up at 0x10"));
    }

    #[test]
    fn disk_index_paging_and_analysis_cover_whole_recording() {
        let (dir, store) = temp_store("index");
        let total = RETAIN + 1500;
        for i in 1..=total {
            rtt(&store, &format!("第 {i} 行"));
        }
        let (mut after, mut seen) = (0u64, 0u64);
        while seen < total as u64 {
            let page = store.query_page(&LogQuery { after, limit: 700, ..Default::default() });
            for row in page["rows"].as_array().unwrap() {
                seen += 1;
                assert_eq!(row["id"], seen);
            }
            after = seen;
        }
        for cursor in [0u64, 255, 256, 257, 1400] {
            let hit = store.wait_for_match(cursor, "行", false, None, None, 60).unwrap();
            assert_eq!(hit["matched_row"]["id"], cursor + 1);
        }
        let rows = store.collect_rows_for_analysis(None, None, 5000);
        assert_eq!((rows.len(), rows[0].id), (5000, total as u64 - 4999));
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn summary_reports_true_template_total_and_truncation() {
        let (dir, store) = temp_store("tpl");
        for i in 0u8..60 {
            let word: String = [b'a' + i / 26, b'a' + i % 26].iter().map(|b| *b as char).collect();
            rtt(&store, &format!("module {word} ready"));
        }
        let sum = store.summarize_logs(None, None, 1000);
        assert_eq!(sum["unique_templates"], 60);
        assert_eq!(sum["templates_truncated"], true);
        assert_eq!(sum["top_templates"].as_array().unwrap().len(), 40);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recordings_limit_removes_oldest_but_never_active_file() {
        let (dir, store) = temp_store("limit");
        rtt(&store, "current");
        for (i, name) in ["old.jsonl", "mid.jsonl"].iter().enumerate() {
            fs::write(dir.join(name), vec![b'x'; 900 * 1024]).unwrap();
            let when = SystemTime::now() - Duration::from_secs(7200 - i as u64 * 3600);
            File::options().write(true).open(dir.join(name)).unwrap().set_modified(when).unwrap();
        }
        fs::write(dir.join("note.txt"), "keep").unwrap();
        assert!(store.enforce_recordings_limit(0).is_none());
        assert!(dir.join("old.jsonl").is_file(), "默认不删除任何录制");
        assert!(store.enforce_recordings_limit(1).unwrap().contains("1 个"));
        assert!(!dir.join("old.jsonl").exists());
        assert!(dir.join("mid.jsonl").is_file() && dir.join("note.txt").is_file());
        assert!(Path::new(store.meta()["file"].as_str().unwrap()).is_file());
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn disk_write_failure_is_reported_once_and_kept_in_status() {
        let (dir, store) = temp_store("werr");
        rtt(&store, "ok");
        // 用只读句柄替换写入端，模拟磁盘故障。
        let path = PathBuf::from(store.meta()["file"].as_str().unwrap());
        store.flush_writer();
        *store.writer.lock().unwrap() = BufWriter::new(File::open(&path).unwrap());
        rtt(&store, "lost");
        store.flush_writer();
        rtt(&store, "lost again");
        store.flush_writer();
        assert!(!store.meta()["write_error"].is_null());
        let page = store.query_page(&LogQuery { tail: Some(20), contains: Some("写入磁盘失败".into()), ..Default::default() });
        assert_eq!(page["rows"].as_array().unwrap().len(), 1);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    const ELF_FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/cortex_m4.elf");

    fn test_daemon(tag: &str) -> (PathBuf, Arc<Daemon>) {
        let dir = std::env::temp_dir().join(format!("probedock-{tag}-{}-{}", std::process::id(), now_ms()));
        fs::create_dir_all(&dir).unwrap();
        let d = Daemon::start(dir.join("rec"), Some(dir.join("config.json")), tag).unwrap();
        (dir, d)
    }

    fn cargo_project(dir: &Path, name: &str) -> String {
        let root = dir.join(name);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        root.display().to_string()
    }

    fn built(project: &str, target: &str, fw: &Path, success: bool, finished_ms: u64) -> LastBuild {
        LastBuild {
            project_path: project.into(),
            target_name: target.into(),
            success,
            firmware_path: Some(fw.display().to_string()),
            elf_path: Some(fw.display().to_string()),
            map_path: None,
            finished_ms,
        }
    }

    #[test]
    fn flash_never_uses_another_projects_or_failed_builds_firmware() {
        let (dir, d) = test_daemon("fw");
        let (a, b) = (cargo_project(&dir, "a"), cargo_project(&dir, "b"));
        let fw_a = dir.join("a.elf");
        fs::copy(ELF_FIXTURE, &fw_a).unwrap();
        {
            let mut cfg = d.config.lock().unwrap();
            cfg.project_path = Some(a.clone());
            cfg.target_name = Some("debug".into());
            cfg.device = Some("STM32F407ZG".into());
            cfg.last_build = Some(built(&a, "debug", &fw_a, true, now_ms()));
        }
        let cfg = d.config.lock().unwrap().clone();
        assert_eq!(d.resolve_active_elf_path(&cfg), Some(fw_a.clone()));
        // 传目录或工程文件都应识别为同一个工程。
        let manifest = format!("{a}/Cargo.toml");
        assert_eq!(d.project_artifacts(&cfg, Some(&manifest), None).unwrap().firmware, Some(fw_a.clone()));

        // 换到还没编译过的工程 B：必须报错，不能拿 A 的固件去烧。
        let flash = |req| d.flash(req).unwrap_err();
        let err = flash(FlashRequest { project_path: Some(b), ..Default::default() });
        assert!(err.contains("没有找到当前工程的固件"), "{err}");
        // 目标名写错不能悄悄换成别的目标。
        let err = flash(FlashRequest { target_name: Some("relese".into()), ..Default::default() });
        assert!(err.contains("relese") && err.contains("release"), "{err}");

        // 最近一次编译失败：旧产物拒绝烧录；之后在 IDE 里编译出的新产物可以。
        d.config.lock().unwrap().last_build = Some(built(&a, "debug", &fw_a, false, now_ms() + 5_000));
        let err = flash(FlashRequest::default());
        assert!(err.contains("编译失败") && err.contains("旧固件"), "{err}");
        d.config.lock().unwrap().last_build = Some(built(&a, "debug", &fw_a, false, 1));
        assert!(!flash(FlashRequest::default()).contains("旧固件"));

        // 编译或烧录进行中不接受第二个任务。
        let guard = d.lock_job().unwrap();
        assert!(flash(FlashRequest::default()).contains("正在"));
        assert!(d.build(BuildRequest::default()).unwrap_err().contains("正在"));
        drop(guard);
        d.disconnect_all();
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn switching_project_in_build_drops_previous_projects_settings() {
        let (dir, d) = test_daemon("switch");
        let work = dir.join("custom");
        fs::create_dir_all(&work).unwrap();
        {
            let mut cfg = d.config.lock().unwrap();
            cfg.project_path = Some(cargo_project(&dir, "old"));
            cfg.target_name = Some("debug".into());
            cfg.rtt_address = Some("0x20001234".into());
            cfg.svd_path = Some("old.svd".into());
        }
        let build = |cmd: String| {
            d.build(BuildRequest {
                project_path: Some(work.display().to_string()),
                toolchain: Some("custom".into()),
                custom_build_cmd: Some(cmd),
                ..Default::default()
            })
            .unwrap()
        };
        let ok = build(format!("cp '{ELF_FIXTURE}' app.elf"));
        assert_eq!(ok["success"], true, "{ok}");
        let cfg = d.config.lock().unwrap().clone();
        assert!(cfg.rtt_address.is_none() && cfg.svd_path.is_none());
        assert!(cfg.custom_firmware_path.is_none(), "编译产物不能写进手填固件路径");
        let last = cfg.last_build.clone().unwrap();
        assert!(last.success && last.firmware_path.unwrap().ends_with("app.elf"));

        assert_eq!(build("echo 'a.c:1:1: error: boom'; exit 1".into())["success"], false);
        let last = d.config.lock().unwrap().last_build.clone().unwrap();
        assert!(!last.success && last.elf_path.is_some(), "失败后仍保留旧符号供诊断");
        assert_eq!(build("cp app.elf app2.elf; mv app2.elf app.elf".into())["success"], true);
        let err = d.build(BuildRequest { toolchain: Some("custom".into()), custom_build_cmd: Some(" ".into()), ..Default::default() });
        assert!(err.is_err());
        assert!(!d.config.lock().unwrap().last_build.as_ref().unwrap().success, "编译器没启动也要记为失败");
        // 界面提交的整份配置不能覆盖守护进程维护的编译记录。
        d.replace_settings(AppConfig::default()).unwrap();
        assert!(d.config.lock().unwrap().last_build.is_some());
        assert!(d.replace_settings(AppConfig { boot_banner_regex: Some("(".into()), ..Default::default() }).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn variable_encoding_infers_type_and_rejects_size_mismatch() {
        let enc = |k: Option<&str>, v: &str, n: u64| encode_variable(k, v, n);
        assert_eq!(enc(None, "1", 1).unwrap(), (vec![1], 1));
        assert_eq!(enc(None, "0x1234", 2).unwrap(), (vec![0x34, 0x12], 2));
        assert_eq!(enc(None, "1.5", 4).unwrap(), (1.5f32.to_le_bytes().to_vec(), 4));
        assert_eq!(enc(Some("i16"), "-2", 2).unwrap(), (vec![0xFE, 0xFF], 2));
        assert_eq!(enc(Some("u64"), "1", 8).unwrap().0.len(), 8);
        // 旧行为：u8 变量默认按 4 字节写，会改写后面 3 个字节。
        assert!(enc(Some("u32"), "1", 1).unwrap_err().contains("1 字节"));
        assert!(enc(None, "1", 12).is_err());
        assert!(enc(None, "1", 0).is_err());
        assert!(enc(None, "256", 1).is_err());
        assert!(enc(Some("i8"), "200", 1).is_err());
        assert!(enc(Some("hex"), "AA BB", 1).is_err());
        assert_eq!(enc(Some("hex"), "AA BB", 4).unwrap(), (vec![0xAA, 0xBB], 0));
    }

    #[test]
    fn realtime_protection_suppresses_automatic_halts() {
        let (dir, d) = test_daemon("rt");
        d.config.lock().unwrap().no_auto_halt = true;
        let req = || ExpectRequest { pattern: Some("never".into()), timeout_ms: Some(50), ..Default::default() };
        let res = d.expect_logs(req()).unwrap();
        assert_eq!(res["timed_out"], true);
        assert!(res["diagnosis_skipped"].is_string() && res["hang_probe"].is_null());
        assert!(d.snapshot(10, true)["diagnosis_skipped"].is_string());
        d.config.lock().unwrap().no_auto_halt = false;
        assert!(d.expect_logs(req()).unwrap()["diagnosis_skipped"].is_null());
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn power_script_receives_action_and_starts_new_epoch() {
        let (dir, d) = test_daemon("power");
        d.config.lock().unwrap().power_cycle_cmd = Some("echo {action}-$PROBEDOCK_POWER_ACTION".into());
        let before = d.store.epoch();
        let res = d.target_power("cycle").unwrap();
        assert_eq!(res["stdout"].as_str().unwrap().trim(), "cycle-cycle");
        assert_eq!(d.store.epoch(), before + 1);
        d.target_power("off").unwrap();
        assert_eq!(d.store.epoch(), before + 1);
        assert!(d.target_power("explode").is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn connect_never_persists_one_shot_rtt_address() {
        let (dir, d) = test_daemon("rtt");
        let connect = || {
            // 没有硬件，连接必然失败，但配置持久化逻辑仍会执行。
            let _ = d.connect(ConnectRequest {
                rtt_mode: Some("direct".into()),
                device: Some("STM32F407ZG".into()),
                rtt_address: Some("0x20000800".into()),
                ..Default::default()
            });
            d.config.lock().unwrap().clone()
        };
        let cfg = connect();
        assert_eq!((cfg.device.as_deref(), cfg.rtt_address.as_deref()), (Some("STM32F407ZG"), None));
        d.replace_settings(AppConfig { rtt_address: Some("0x20000400".into()), ..cfg }).unwrap();
        let cfg = connect();
        assert_eq!(cfg.rtt_address.as_deref(), Some("0x20000400"));
        let _ = fs::remove_dir_all(dir);
    }
}
