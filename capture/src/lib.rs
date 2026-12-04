pub mod build;
pub mod config;
pub mod discover;
pub mod elf;
mod http_auth;
pub mod input;
pub mod jlink;
pub mod keil;
pub mod mcp;
pub mod probe;
pub mod svd;

use build::{build_project, inspect_project, BuildRequest as MultiBuildRequest};
use config::{default_config_path, default_recordings_dir, load_config, save_config, AppConfig};
use discover::{discover_environment, list_serial_ports, EnvironmentSummary};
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
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use svd::{decode_register_value, discover_svd_file, SvdIndex};

pub const PORT: u16 = 37651;
const RETAIN: usize = 4000;
const DEFAULT_BATCH: usize = 256;
const MAX_BATCH: usize = 1000;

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
    pub channel: Option<u32>,
    pub contains: Option<String>,
    pub include_raw: bool,
    pub compact: bool,
}

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(default)]
pub struct ExpectRequest {
    pub after: Option<u64>,
    pub pattern: Option<String>,
    pub patterns: Option<Vec<String>>,
    pub fail_patterns: Option<Vec<String>>,
    pub regex: bool,
    pub source: Option<String>,
    pub epoch: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub on_timeout_diagnose: Option<bool>,
}

pub fn normalize_log_template(text: &str) -> String {
    let hex_re = Regex::new(r"0x[0-9a-fA-F]+").unwrap();
    let float_re = Regex::new(r"(^|[^A-Za-z_])-?\d+\.\d+").unwrap();
    let int_re = Regex::new(r"(^|[^A-Za-z_])-?\d+").unwrap();
    let step1 = hex_re.replace_all(text.trim(), "<HEX>");
    let step2 = float_re.replace_all(&step1, "${1}<NUM>");
    int_re.replace_all(&step2, "${1}<NUM>").into_owned()
}

pub fn is_crash_or_assert_line(text: &str) -> bool {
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

struct SessionInner {
    id: String,
    label: String,
    out_dir: PathBuf,
    path: PathBuf,
    epoch: u64,
    next_id: u64,
    unflushed: usize,
    recent_resets: VecDeque<u64>,
    reset_loop_alerted: bool,
    rows: VecDeque<Row>,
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
            inner: Mutex::new(SessionInner {
                id,
                label: label.to_owned(),
                out_dir,
                path,
                epoch: 1,
                next_id: 1,
                unflushed: 0,
                recent_resets: VecDeque::new(),
                reset_loop_alerted: false,
                rows: VecDeque::new(),
            }),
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

    pub fn push_with_direction(
        &self,
        source: String,
        direction: Option<String>,
        channel: Option<u32>,
        channel_name: Option<String>,
        raw_text: String,
        bump_epoch: bool,
    ) -> Row {
        let clean = strip_ansi(&raw_text);
        let raw = (clean != raw_text).then_some(raw_text);

        let (row, trigger_reset_loop_warn) = {
            let mut st = self.inner.lock().unwrap();
            let now = now_ms();
            let mut trigger_loop = false;
            if bump_epoch {
                st.epoch += 1;
                st.recent_resets.push_back(now);
                while let Some(&front) = st.recent_resets.front() {
                    if now.saturating_sub(front) > 15_000 {
                        st.recent_resets.pop_front();
                    } else {
                        break;
                    }
                }
                if st.recent_resets.len() >= 4 && !st.reset_loop_alerted {
                    st.reset_loop_alerted = true;
                    trigger_loop = true;
                } else if st.recent_resets.len() <= 2 {
                    st.reset_loop_alerted = false;
                }
            }
            let row = Row {
                id: st.next_id,
                ts: now,
                epoch: st.epoch,
                source,
                direction,
                channel,
                channel_name,
                text: clean,
                raw,
            };
            st.next_id += 1;
            if st.rows.len() == RETAIN {
                st.rows.pop_front();
            }
            st.rows.push_back(row.clone());

            if let Ok(mut bytes) = serde_json::to_vec(&row) {
                bytes.push(b'\n');
                let mut w = self.writer.lock().unwrap();
                let _ = w.write_all(&bytes);
                st.unflushed += 1;
                if bump_epoch || row.source == "SYS" || st.unflushed >= 32 {
                    let _ = w.flush();
                    st.unflushed = 0;
                }
            }
            (row, trigger_loop)
        };
        if trigger_reset_loop_warn {
            let _ = self.push_internal_alert(
                "⚠ 检测到设备在 15 秒内连续重启 >= 4 次（疑似 Watchdog/Fault 重启循环）".into(),
            );
        }
        self.notify.notify_all();
        row
    }

    fn push_internal_alert(&self, text: String) -> Row {
        let row = {
            let mut st = self.inner.lock().unwrap();
            let row = Row {
                id: st.next_id,
                ts: now_ms(),
                epoch: st.epoch,
                source: "SYS".into(),
                direction: None,
                channel: None,
                channel_name: None,
                text,
                raw: None,
            };
            st.next_id += 1;
            if st.rows.len() == RETAIN {
                st.rows.pop_front();
            }
            st.rows.push_back(row.clone());
            if let Ok(mut bytes) = serde_json::to_vec(&row) {
                bytes.push(b'\n');
                let mut w = self.writer.lock().unwrap();
                let _ = w.write_all(&bytes);
                let _ = w.flush();
                st.unflushed = 0;
            }
            row
        };
        self.notify.notify_all();
        row
    }

    fn flush_writer(&self) {
        let mut st = self.inner.lock().unwrap();
        let mut w = self.writer.lock().unwrap();
        let _ = w.flush();
        st.unflushed = 0;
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
                st.id = id;
                st.path = path;
                st.epoch = 1;
                st.next_id = 1;
                st.unflushed = 0;
                st.recent_resets.clear();
                st.reset_loop_alerted = false;
                st.rows.clear();
            } else {
                st.epoch += 1;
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
        json!({
            "session": st.id,
            "label": st.label,
            "file": st.path.display().to_string(),
            "epoch": st.epoch,
            "first": first,
            "last": last,
            "in_memory": st.rows.len(),
            "reset_loop_detected": st.reset_loop_alerted,
        })
    }

    pub fn query_page(&self, q: &LogQuery) -> Value {
        let tail_count = q.tail.map(|t| t.clamp(1, MAX_BATCH));
        let (session_id, label, path, epoch, first_mem, last, cursor, limit, needs_disk, fast_mem) = {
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
                                match dir {
                                    Some("tx") if src == "SYS" => {
                                        let label = ch_name.unwrap_or(src);
                                        format!("[#{id} {label} TX] {txt}")
                                    }
                                    Some("rx") => {
                                        if src == "RTT" {
                                            if let Some(ch) = r["channel"].as_u64() {
                                                return format!("[#{id} RTT#{ch} RX] {txt}");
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
        if let Ok(f) = File::open(&path) {
            for line in BufReader::new(f).lines().map_while(Result::ok) {
                if let Ok(mut row) = serde_json::from_str::<Row>(&line) {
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
        if let Some(ref src) = q.source {
            if !src.eq_ignore_ascii_case("ALL") && !r.source.eq_ignore_ascii_case(src) {
                return false;
            }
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

    pub fn wait_for_match(
        &self,
        after: u64,
        pattern: &str,
        use_regex: bool,
        source: Option<&str>,
        epoch: Option<u64>,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        let re = if use_regex {
            Some(Regex::new(pattern).map_err(|e| format!("正则表达式无效：{e}"))?)
        } else {
            None
        };
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(50, 120_000));

        let row_matches = |r: &Row, min_id: u64| -> bool {
            if r.id <= min_id {
                return false;
            }
            if let Some(ep) = epoch {
                if r.epoch != ep {
                    return false;
                }
            }
            if let Some(src) = source {
                if !src.eq_ignore_ascii_case("ALL") && !r.source.eq_ignore_ascii_case(src) {
                    return false;
                }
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
                Some((st.id.clone(), st.epoch, st.path.clone(), first_mem, last))
            } else {
                None
            };
            (scan_from, snap)
        };

        let mut scan_from = initial_scan_from;
        if let Some((session_id, cur_epoch, path, first_mem, last_snap)) = disk_snapshot {
            self.flush_writer();
            if let Ok(f) = File::open(&path) {
                let mut recent: VecDeque<Row> = VecDeque::with_capacity(30);
                for line in BufReader::new(f).lines().map_while(Result::ok) {
                    if let Ok(row) = serde_json::from_str::<Row>(&line) {
                        if row.id <= scan_from {
                            continue;
                        }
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
                                "recent_rows": recent.into_iter().collect::<Vec<_>>(),
                                "last": last_snap,
                            }));
                        }
                    }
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

    pub fn expect_logs(
        &self,
        patterns: &[String],
        fail_patterns: &[String],
        after: u64,
        use_regex: bool,
        source: Option<&str>,
        epoch: Option<u64>,
        timeout_ms: u64,
    ) -> Result<Value, String> {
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
            if r.id <= min_id {
                return false;
            }
            if let Some(ep) = epoch {
                if r.epoch != ep {
                    return false;
                }
            }
            if let Some(src) = source {
                if !src.eq_ignore_ascii_case("ALL") && !r.source.eq_ignore_ascii_case(src) {
                    return false;
                }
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
                Some((st.id.clone(), st.epoch, st.path.clone(), first_mem, last))
            } else {
                None
            };
            (scan_from, snap)
        };

        let mut scan_from = initial_scan_from;
        if let Some((session_id, cur_epoch, path, first_mem, last_snap)) = disk_snapshot {
            self.flush_writer();
            if let Ok(f) = File::open(&path) {
                let mut recent: VecDeque<Row> = VecDeque::with_capacity(30);
                for line in BufReader::new(f).lines().map_while(Result::ok) {
                    if let Ok(row) = serde_json::from_str::<Row>(&line) {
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
                                "recent_rows": recent.into_iter().collect::<Vec<_>>(),
                            }));
                        }
                        if step < target_pats.len() && target_pats[step].1.is_match(&row.text) {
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
                                    "recent_rows": recent.into_iter().collect::<Vec<_>>(),
                                    "last": last_snap,
                                }));
                            }
                        }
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

    pub fn collect_rows_for_analysis(
        &self,
        epoch: Option<u64>,
        source: Option<&str>,
        max_rows: usize,
    ) -> Vec<Row> {
        let (path, first_mem, mut mem_rows) = {
            let st = self.inner.lock().unwrap();
            let first_mem = st.rows.front().map_or(1, |r| r.id);
            let matched: Vec<Row> = st
                .rows
                .iter()
                .filter(|r| {
                    epoch.is_none_or(|ep| r.epoch == ep)
                        && source.is_none_or(|s| s.eq_ignore_ascii_case("ALL") || r.source.eq_ignore_ascii_case(s))
                })
                .cloned()
                .collect();
            (st.path.clone(), first_mem, matched)
        };
        if mem_rows.len() < max_rows && first_mem > 1 && path.is_file() {
            self.flush_writer();
            if let Ok(f) = File::open(&path) {
                let mut disk_rows = Vec::new();
                for line in BufReader::new(f).lines().map_while(Result::ok) {
                    if let Ok(row) = serde_json::from_str::<Row>(&line) {
                        if row.id >= first_mem {
                            break;
                        }
                        if epoch.is_none_or(|ep| row.epoch == ep)
                            && source.is_none_or(|s| {
                                s.eq_ignore_ascii_case("ALL") || row.source.eq_ignore_ascii_case(s)
                            })
                        {
                            disk_rows.push(row);
                        }
                    }
                }
                disk_rows.extend(mem_rows);
                mem_rows = disk_rows;
            }
        }
        if mem_rows.len() > max_rows {
            mem_rows.split_off(mem_rows.len() - max_rows)
        } else {
            mem_rows
        }
    }

    pub fn summarize_logs(&self, epoch: Option<u64>, source: Option<&str>, max_rows: usize) -> Value {
        let rows = self.collect_rows_for_analysis(epoch, source, max_rows.clamp(10, 10_000));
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
        templates.truncate(40);

        json!({
            "total_rows_analyzed": rows.len(),
            "unique_templates": templates.len(),
            "source_counts": source_counts,
            "top_templates": templates,
            "errors": errors,
            "warnings": warnings,
        })
    }

    pub fn compare_epochs(&self, epoch_a: u64, epoch_b: u64, source: Option<&str>) -> Value {
        let rows_a = self.collect_rows_for_analysis(Some(epoch_a), source, 10_000);
        let rows_b = self.collect_rows_for_analysis(Some(epoch_b), source, 10_000);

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
}

type CachedSym = (PathBuf, Option<SystemTime>, ElfSymbolizer);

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
    prev_footprint: Mutex<Option<MemoryFootprint>>,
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
        choose_probe_backend(wanted, selector, env.jlink.found, &dll_probes, &prs_probes)
    }

    fn save_settings(&self, update: impl FnOnce(&mut AppConfig)) -> io::Result<(PathBuf, AppConfig)> {
        let mut cfg = self.config.lock().unwrap();
        let mut next = cfg.clone();
        update(&mut next);
        let clean = next.normalized();
        let path = save_config(&clean, Some(&self.config_path))?;
        let rtt_raw = clean.rtt_framing == "raw";
        let uart_raw = clean.uart_framing == "raw";
        self.rtt_raw_framing.store(rtt_raw, Ordering::Relaxed);
        self.telnet.set_raw_mode(rtt_raw);
        self.uart.set_raw_mode(uart_raw);
        *cfg = clean.clone();
        Ok((path, clean))
    }

    fn remember_connection_config(&self, cfg: AppConfig) {
        let mut current = self.config.lock().unwrap();
        let _ = save_config(&cfg, Some(&self.config_path));
        *current = cfg;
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
        if self.use_probe_rs_active() {
            let mode = reset_mode.unwrap_or("normal");
            self.probe_rs.reset(mode)?;
            if halt {
                self.probe_rs.halt()?;
            }
            Ok(())
        } else {
            self.jlink.reset(halt, reset_mode)
        }
    }

    pub fn target_halt(&self) -> Result<(), String> {
        if self.use_probe_rs_active() {
            self.probe_rs.halt()
        } else {
            self.jlink.halt()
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
        self.rtt_raw_framing
            .store(cfg.rtt_framing == "raw", Ordering::Relaxed);

        if wants_telnet {
            self.telnet
                .start(cfg.rtt_telnet_port, cfg.rtt_framing == "raw")?;
            *self.rtt_mode.lock().unwrap() = "telnet".into();
            return Ok(());
        }

        let dev = cfg
            .device
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "请填写目标芯片型号（如 STM32F407ZGT6）".to_owned())?
            .to_owned();

        let selector = cfg.probe_serial.clone();
        let backend = self.select_effective_backend(
            Some(&cfg.probe_backend),
            selector.as_deref(),
            cfg.jlink_dir.as_deref(),
        );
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
        self.uart.start(UartConfig {
            port,
            baud: cfg.uart_baud,
            data_bits: cfg.uart_data_bits,
            parity: cfg.uart_parity.clone(),
            stop_bits: cfg.uart_stop_bits,
            dtr: cfg.uart_dtr,
            rts: cfg.uart_rts,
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
        self.activate_probe_transport(&cfg, rtt_addr)?;
        self.remember_connection_config(cfg);
        self.store.set_label("硬件采集");
        Ok(self.status_json_with_refresh(false))
    }

    pub fn disconnect_jlink(&self) -> Value {
        let _ = self.jlink.disconnect();
        let _ = self.probe_rs.disconnect();
        self.telnet.stop();
        self.status_json_with_refresh(false)
    }

    pub fn connect_uart(&self, req: ConnectRequest) -> Result<Value, String> {
        let mut cfg = self.apply_connect_request(req);
        if cfg.uart_port.as_deref().is_none_or(|s| s.trim().is_empty()) {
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
            .ok_or_else(|| "未检测到可用串口，请在左侧手动输入或选择 COM 口".to_owned())?;
        let port = validate_com_name(port_raw)?;
        self.stop_demo();
        let res = self.activate_uart_transport(port, &cfg);
        self.remember_connection_config(cfg);
        res?;
        self.store.set_label("硬件采集");
        Ok(self.status_json_with_refresh(false))
    }

    pub fn disconnect_uart(&self) -> Value {
        self.uart.stop();
        self.status_json_with_refresh(false)
    }

    pub fn connect(&self, req: ConnectRequest) -> Result<Value, String> {
        let cfg = self.apply_connect_request(req);

        let wants_direct_rtt = cfg.rtt_mode.eq_ignore_ascii_case("direct")
            && cfg.device.as_deref().is_some_and(|s| !s.trim().is_empty());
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

        let mut ok_count = 0usize;
        let mut errs: Vec<String> = Vec::new();

        if wants_direct_rtt || wants_telnet {
            match self.activate_probe_transport(&cfg, validated_rtt_addr) {
                Ok(()) => ok_count += 1,
                Err(e) => errs.push(format!("J-Link/RTT: {e}")),
            }
        } else {
            let _ = self.jlink.disconnect();
            let _ = self.probe_rs.disconnect();
            self.telnet.stop();
        }

        if let Some(port) = validated_uart_port {
            match self.activate_uart_transport(port, &cfg) {
                Ok(()) => ok_count += 1,
                Err(e) => errs.push(format!("串口: {e}")),
            }
        } else {
            self.uart.stop();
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
        let _ = self.jlink.disconnect();
        let _ = self.probe_rs.disconnect();
        self.telnet.stop();
        self.uart.stop();
    }

    pub fn set_uart_lines(&self, dtr: Option<bool>, rts: Option<bool>) -> Result<Value, String> {
        let cur = self.uart.status();
        let next_dtr = dtr.unwrap_or(cur.dtr);
        let next_rts = rts.unwrap_or(cur.rts);
        self.uart.set_control_lines(next_dtr, next_rts)?;
        {
            let mut cfg = self.config.lock().unwrap();
            cfg.uart_dtr = next_dtr;
            cfg.uart_rts = next_rts;
            let clean = cfg.clone().normalized();
            let _ = save_config(&clean, Some(&self.config_path));
            *cfg = clean;
        }
        Ok(json!({ "ok": true, "uart": self.uart.status() }))
    }

    pub fn resolve_active_rtt_addr(&self, cfg: &AppConfig) -> Option<u32> {
        if let Some(proj) = cfg.project_path.as_deref() {
            if let Ok(info) = inspect_project(Some(proj), None, cfg.custom_build_cmd.as_deref()) {
                let target = cfg
                    .target_name
                    .as_deref()
                    .and_then(|n| {
                        info.targets
                            .iter()
                            .find(|t| t.name.eq_ignore_ascii_case(n))
                    })
                    .or_else(|| info.targets.first());
                if let Some(t) = target {
                    if let Some(ref addr) = t.rtt_address {
                        if let Ok(parsed) = parse_hex_addr(addr) {
                            return Some(parsed);
                        }
                    }
                    if let Some(found) = resolve_rtt_address(
                        t.elf_path.as_deref().map(Path::new),
                        t.map_path.as_deref().map(Path::new),
                    ) {
                        return Some(found);
                    }
                }
            }
        }
        if let Some(fw) = cfg.custom_firmware_path.as_deref() {
            return resolve_rtt_address(Some(Path::new(fw)), None);
        }
        None
    }

    pub fn resolve_active_elf_path(&self, cfg: &AppConfig) -> Option<PathBuf> {
        if let Some(proj) = cfg.project_path.as_deref() {
            if let Ok(info) = inspect_project(Some(proj), None, cfg.custom_build_cmd.as_deref()) {
                let target = cfg
                    .target_name
                    .as_deref()
                    .and_then(|n| {
                        info.targets
                            .iter()
                            .find(|t| t.name.eq_ignore_ascii_case(n))
                    })
                    .or_else(|| info.targets.first());
                if let Some(p) = target.and_then(|t| t.elf_path.as_deref()).map(PathBuf::from) {
                    if p.is_file() {
                        return Some(p);
                    }
                }
            }
        }
        if let Some(fw) = cfg.custom_firmware_path.as_deref() {
            let p = PathBuf::from(fw);
            let ext = p
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if (ext == "axf" || ext == "elf" || ext == "out") && p.is_file() {
                return Some(p);
            }
        }
        None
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
        let _build_lock = self.build_mutex.lock().unwrap();
        let cfg = self.config.lock().unwrap().clone();
        let proj = req.project_path.or(cfg.project_path.clone());
        let target = req.target_name.or(cfg.target_name.clone());
        let uv4 = req.uv4_path.or(cfg.uv4_path.clone());
        let custom_cmd = req.custom_build_cmd.or(cfg.custom_build_cmd.clone());
        let timeout = req.timeout_secs.unwrap_or(120);

        self.store.push(
            "SYS".into(),
            None,
            None,
            format!(
                "开始编译工程 [{}]：{}",
                req.toolchain.as_deref().unwrap_or("auto"),
                proj.as_deref()
                    .or(custom_cmd.as_deref())
                    .unwrap_or("default")
            ),
            false,
        );
        let result = build_project(MultiBuildRequest {
            project_path: proj.as_deref(),
            toolchain: req.toolchain.as_deref(),
            target_name: target.as_deref(),
            rebuild: req.rebuild,
            timeout_secs: timeout,
            custom_uv4_path: uv4.as_deref(),
            custom_build_cmd: custom_cmd.as_deref(),
            custom_firmware_path: cfg.custom_firmware_path.as_deref(),
            device_hint: cfg.device.as_deref(),
        })?;

        // Update persisted config with resolved target/device/project when build inspected it.
        {
            let mut next = self.config.lock().unwrap();
            next.project_path = Some(result.project_path.clone());
            next.target_name = Some(result.target_name.clone());
            if !result.device.is_empty() {
                next.device = Some(result.device.clone());
            }
            if let Some(ref addr) = result.rtt_address {
                next.rtt_address = Some(addr.clone());
            }
            if let Some(ref fw) = result.firmware_path {
                next.custom_firmware_path = Some(fw.clone());
            }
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
        self.store.push("SYS".into(), None, None, summary, false);

        let mut out = serde_json::to_value(&result).map_err(|e| e.to_string())?;
        if let Some(mut fp) = compute_footprint(
            result.axf_path.as_deref().map(Path::new),
            result.map_path.as_deref().map(Path::new),
            result.flash_limit_bytes,
            result.ram_limit_bytes,
        ) {
            let mut prev = self.prev_footprint.lock().unwrap();
            if let Some(ref old) = *prev {
                fp.flash_delta_bytes =
                    Some(fp.flash_used_bytes as i64 - old.flash_used_bytes as i64);
                fp.ram_delta_bytes = Some(fp.ram_used_bytes as i64 - old.ram_used_bytes as i64);
            }
            *prev = Some(fp.clone());
            out["footprint"] = serde_json::to_value(&fp).unwrap_or(Value::Null);
        }
        Ok(out)
    }

    pub fn flash(&self, req: FlashRequest) -> Result<Value, String> {
        let cfg = self.config.lock().unwrap().clone();
        let proj_path = req.project_path.or(cfg.project_path.clone());
        let target_name = req.target_name.or(cfg.target_name.clone());

        let mut proj_device: Option<String> = None;
        let mut proj_axf: Option<PathBuf> = None;
        let mut proj_hex: Option<PathBuf> = None;
        let mut proj_map: Option<PathBuf> = None;

        if let Some(ref p) = proj_path {
            if let Ok(info) = inspect_project(Some(p), None, cfg.custom_build_cmd.as_deref()) {
                if let Some(t) = target_name
                    .as_deref()
                    .and_then(|n| info.targets.iter().find(|t| t.name.eq_ignore_ascii_case(n)))
                    .or_else(|| info.targets.first())
                {
                    if let Some(ref d) = t.device {
                        if !d.is_empty() {
                            proj_device = Some(d.clone());
                        }
                    }
                    if let Some(ref e) = t.elf_path {
                        let ep = PathBuf::from(e);
                        if ep.is_file() {
                            proj_axf = Some(ep);
                        }
                    }
                    if let Some(ref h) = t.hex_path {
                        let hp = PathBuf::from(h);
                        if hp.is_file() {
                            proj_hex = Some(hp);
                        }
                    }
                    if let Some(ref m) = t.map_path {
                        let mp = PathBuf::from(m);
                        if mp.is_file() {
                            proj_map = Some(mp);
                        }
                    }
                }
            }
        }

        let firmware = req
            .firmware_path
            .map(PathBuf::from)
            .or_else(|| proj_hex.clone())
            .or_else(|| proj_axf.clone())
            .or_else(|| cfg.custom_firmware_path.as_deref().map(PathBuf::from))
            .ok_or_else(|| "请提供待烧录的固件路径（.hex / .axf / .elf / .bin）或先编译工程".to_owned())?;

        let elf_path = req.elf_path.map(PathBuf::from).or(proj_axf).or_else(|| {
            let ext = firmware
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            (ext == "axf" || ext == "elf" || ext == "out").then(|| firmware.clone())
        });
        let map_path = req.map_path.map(PathBuf::from).or(proj_map);

        let device = req
            .device
            .or(cfg.device.clone())
            .or(proj_device)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "请指定 MCU 芯片型号（如 STM32F407ZG）".to_owned())?;

        let base_addr = match req.base_addr.as_deref() {
            Some(s) if !s.trim().is_empty() => parse_hex_addr(s)?,
            _ => 0x0800_0000,
        };
        let explicit_rtt = match req.rtt_address.as_deref() {
            Some(s) if !s.trim().is_empty() => Some(parse_hex_addr(s)?),
            _ => None,
        };
        let selector = req.probe_id.or_else(|| cfg.probe_serial.clone());
        let serial_number = req
            .serial_number
            .or_else(|| selector.as_deref().and_then(|s| s.parse::<u32>().ok()));

        let backend = self.select_effective_backend(
            req.probe_backend.as_deref(),
            selector.as_deref(),
            req.jlink_dir.as_deref(),
        );
        let flash_params = FlashParams {
            firmware_path: firmware,
            base_addr,
            elf_path: elf_path.clone(),
            map_path,
            explicit_rtt_addr: explicit_rtt,
            force: req.force,
            connect: JLinkConnectParams {
                jlink_dir: req.jlink_dir.or(cfg.jlink_dir.clone()),
                serial_number,
                device: device.clone(),
                interface: req.interface.unwrap_or(cfg.interface.clone()),
                speed_khz: req.speed_khz.unwrap_or(cfg.speed_khz),
                rtt_address: explicit_rtt,
            },
        };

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
        if let Some(ref addr) = res.rtt_address {
            let mut guard = self.config.lock().unwrap();
            if guard.rtt_address.as_deref() != Some(addr.as_str()) {
                guard.rtt_address = Some(addr.clone());
                let _ = save_config(&guard, Some(&self.config_path));
            }
        }
        let mut val = serde_json::to_value(&res).map_err(|e| e.to_string())?;
        if let Some(ref sha) = res.sha256 {
            let mut guard = self.flash_loop_guard.lock().unwrap();
            if guard.0.as_ref() == Some(sha) {
                guard.1 += 1;
            } else {
                *guard = (Some(sha.clone()), 1);
            }
            if guard.1 >= 6 {
                val["loop_warning"] = json!(format!(
                    "相同固件已连续烧录 {} 次，建议先检查逻辑修改或 Fault 诊断而非继续重刷",
                    guard.1
                ));
            }
        }
        Ok(val)
    }

    pub fn maybe_annotate_crash_line(&self, source: &str, text: &str) {
        if source == "SYS" || !is_crash_or_assert_line(text) {
            return;
        }
        let cfg = self.config.lock().unwrap().clone();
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
            .push_internal_alert(format!("SYM: {}", desc.join(" | ")));
    }

    pub fn resolve_svd(&self, svd_override: Option<&str>) -> Result<Arc<SvdIndex>, String> {
        let cfg = self.config.lock().unwrap().clone();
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
    ) -> Result<Value, String> {
        let idx = self.resolve_svd(svd_override)?;
        let periph = idx.get_peripheral(peripheral)?;
        let target_regs: Vec<_> = match register.map(str::trim).filter(|s| !s.is_empty()) {
            Some(rname) => {
                let found = periph
                    .registers
                    .iter()
                    .find(|r| r.name.eq_ignore_ascii_case(rname))
                    .ok_or_else(|| format!("外设 {} 中未找到寄存器 `{rname}`", periph.name))?;
                vec![found]
            }
            None => periph.registers.iter().take(48).collect(),
        };

        let mut decoded = Vec::with_capacity(target_regs.len());
        for reg in target_regs {
            let addr = u32::try_from(reg.address)
                .map_err(|_| format!("寄存器地址超出 32 位范围: 0x{:X}", reg.address))?;
            let width = match reg.size_bits {
                8 => 1,
                16 => 2,
                _ => 4,
            };
            let bytes = self.target_read_mem(addr, (width as usize).min(4), width)?;
            let mut raw = 0u32;
            for (i, b) in bytes.iter().take(4).enumerate() {
                raw |= u32::from(*b) << (i * 8);
            }
            decoded.push(decode_register_value(reg, raw));
        }

        Ok(json!({
            "svd_path": idx.path,
            "peripheral": periph.name,
            "base_address": format!("0x{:08X}", periph.base_address),
            "truncated": register.is_none() && periph.registers.len() > 48,
            "registers": decoded,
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
        let cfg = self.config.lock().unwrap().clone();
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
        let cfg = self.config.lock().unwrap().clone();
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
        let scalar: Value = match kind_hint.unwrap_or("") {
            "i8" if !bytes.is_empty() => json!(bytes[0] as i8),
            "u8" if !bytes.is_empty() => json!(bytes[0]),
            "i16" if bytes.len() >= 2 => json!(i16::from_le_bytes([bytes[0], bytes[1]])),
            "u16" if bytes.len() >= 2 => json!(u16::from_le_bytes([bytes[0], bytes[1]])),
            "i32" if bytes.len() >= 4 => json!(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
            "f32" if bytes.len() >= 4 => json!(f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])),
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

    pub fn write_variable(&self, name: &str, kind: &str, value_str: &str) -> Result<Value, String> {
        let cfg = self.config.lock().unwrap().clone();
        let elf = self
            .resolve_active_elf_path(&cfg)
            .ok_or_else(|| "需要可用的 .axf/.elf 符号表才能按变量名写入".to_owned())?;
        let sym = find_symbol(&elf, name)?;
        let (bytes, width): (Vec<u8>, u32) = match kind.trim().to_ascii_lowercase().as_str() {
            "u8" => {
                let v = if value_str.trim().starts_with("0x") {
                    u8::from_str_radix(&value_str.trim()[2..], 16).map_err(|_| "无效 u8 值")?
                } else {
                    value_str.trim().parse::<u8>().map_err(|_| "无效 u8 值")?
                };
                (vec![v], 1)
            }
            "i8" => {
                let v = value_str.trim().parse::<i8>().map_err(|_| "无效 i8 值")?;
                (vec![v as u8], 1)
            }
            "u16" => {
                let v = u16::try_from(parse_hex_addr(value_str)?).map_err(|_| "超出 u16 范围")?;
                (v.to_le_bytes().to_vec(), 2)
            }
            "i16" => {
                let v = value_str.trim().parse::<i16>().map_err(|_| "无效 i16 值")?;
                (v.to_le_bytes().to_vec(), 2)
            }
            "i32" => {
                let v = value_str.trim().parse::<i32>().map_err(|_| "无效 i32 值")?;
                (v.to_le_bytes().to_vec(), 4)
            }
            "f32" => {
                let v = value_str.trim().parse::<f32>().map_err(|_| "无效 f32 值")?;
                (v.to_le_bytes().to_vec(), 4)
            }
            "hex" => (parse_hex_bytes(value_str)?, 0),
            _ => {
                let v = parse_hex_addr(value_str)?;
                (v.to_le_bytes().to_vec(), 4)
            }
        };
        let written = self.target_write_mem(sym.addr_u32, bytes, width)?;
        Ok(json!({
            "ok": true,
            "symbol": sym.name,
            "address": sym.address,
            "bytes_written": written,
        }))
    }

    pub fn expect_logs(&self, req: ExpectRequest) -> Result<Value, String> {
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
            req.after.unwrap_or(0),
            req.regex,
            req.source.as_deref(),
            req.epoch,
            req.timeout_ms.unwrap_or(10_000),
        )?;

        if res["timed_out"].as_bool() == Some(true) && req.on_timeout_diagnose != Some(false) {
            let cfg = self.config.lock().unwrap().clone();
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

    pub fn snapshot(&self, log_tail: usize) -> Value {
        let status = self.status_json_with_refresh(false);
        let logs = self.store.query_page(&LogQuery {
            tail: Some(log_tail.clamp(10, 200)),
            compact: true,
            ..Default::default()
        });
        let diag = if self.active_probe_status().connected {
            self.diagnose(None).ok()
        } else {
            None
        };
        let footprint = self.prev_footprint.lock().unwrap().clone();
        json!({
            "status": status,
            "logs": logs,
            "diagnosis": diag,
            "footprint": footprint,
        })
    }

    pub fn target_power(&self, action: &str) -> Result<Value, String> {
        let cfg = self.config.lock().unwrap().clone();
        let act = action.trim().to_ascii_lowercase();
        if let Some(ref custom) = cfg.power_cycle_cmd {
            let out = std::process::Command::new("cmd")
                .args(["/C", custom])
                .output()
                .map_err(|e| format!("执行自定义电源脚本失败: {e}"))?;
            return Ok(json!({
                "ok": out.status.success(),
                "mode": "custom_cmd",
                "status_code": out.status.code(),
                "stdout": String::from_utf8_lossy(&out.stdout),
                "stderr": String::from_utf8_lossy(&out.stderr),
            }));
        }
        match act.as_str() {
            "on" => {
                self.jlink.set_target_power(true)?;
                self.store.push("SYS".into(), None, None, "J-Link 5V 供电已开启".into(), false);
            }
            "off" => {
                self.jlink.set_target_power(false)?;
                self.store.push("SYS".into(), None, None, "J-Link 5V 供电已关闭".into(), false);
            }
            "cycle" => {
                self.jlink.set_target_power(false)?;
                thread::sleep(Duration::from_millis(500));
                self.jlink.set_target_power(true)?;
                self.store.push("SYS".into(), None, None, "J-Link 5V 供电已重启上电 (500ms)".into(), true);
            }
            _ => return Err(format!("不支持的电源动作 `{action}`（支持 on / off / cycle）")),
        }
        Ok(json!({ "ok": true, "action": act }))
    }

    pub fn diagnose(&self, elf_override: Option<&str>) -> Result<Value, String> {
        let cfg = self.config.lock().unwrap().clone();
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
                            daemon.maybe_annotate_crash_line(&row.source, &row.text);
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
                        daemon.maybe_annotate_crash_line(&row.source, &row.text);
                    }
                }
            }
            Ok(JLinkEvent::Sys { text }) => {
                daemon.store.push("SYS".into(), None, None, text, false);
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
                        daemon.maybe_annotate_crash_line(&row.source, &row.text);
                    }
                }
                daemon.store.push("SYS".into(), None, None, text, true);
            }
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
                        daemon.maybe_annotate_crash_line(&row.source, &row.text);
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
                daemon.maybe_annotate_crash_line(&row.source, &row.text);
            }
            StreamEvent::Sys { text } => {
                daemon.store.push("SYS".into(), None, None, text, false);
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
                channel,
                contains,
                include_raw,
                compact,
            }))
        }
        ("GET", "/api/logs/summarize") => {
            let epoch = params.get("epoch").and_then(|s| s.parse::<u64>().ok());
            let source = params.get("source").map(String::as_str);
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
            let source = params.get("source").map(String::as_str);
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
            json_ok(daemon.snapshot(tail))
        }
        ("GET", "/api/wait") => {
            let after = params
                .get("after")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let pattern = params.get("pattern").cloned().unwrap_or_default();
            if pattern.is_empty() {
                return json_err("400 Bad Request", "pattern 参数不能为空");
            }
            let use_regex = params.get("regex").is_some_and(|v| v == "1" || v == "true");
            let source = params.get("source").map(String::as_str);
            let epoch = params.get("epoch").and_then(|s| s.parse::<u64>().ok());
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(10_000);
            match daemon
                .store
                .wait_for_match(after, &pattern, use_regex, source, epoch, timeout_ms)
            {
                Ok(v) => json_ok(v),
                Err(e) => json_err("400 Bad Request", e),
            }
        }
        ("GET", "/api/status") => {
            let refresh = params.get("refresh").is_some_and(|v| v == "1" || v == "true");
            let mut status = daemon.status_json_with_refresh(refresh);
            status["http_auth"] = json!(1);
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
            Ok(cfg) => match daemon.save_settings(|current| *current = cfg) {
                Ok((path, clean)) => json_ok(json!({ "ok": true, "path": path.display().to_string(), "config": clean })),
                Err(e) => json_err("500 Internal Server Error", format!("保存配置失败：{e}")),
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
        ("POST", "/api/target/reset") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_else(|_| json!({}));
            let mode = v["mode"].as_str().unwrap_or("normal");
            if mode.eq_ignore_ascii_case("uart_rts") {
                let ms = v["ms"].as_u64().unwrap_or(100);
                match daemon.uart.pulse_reset(ms) {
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
            let cfg = daemon.config.lock().unwrap().clone();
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
            let kind = v["type"].as_str().unwrap_or("u32");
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
            match daemon.read_svd_peripheral(v["svd_path"].as_str(), periph, v["register"].as_str()) {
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
                    if daemon.use_probe_rs_active() {
                        let addr_res = v["symbol"]
                            .as_str()
                            .or(v["address"].as_str())
                            .map(|t| daemon.resolve_address_or_symbol(t, None))
                            .unwrap_or_else(|| {
                                v["handle"]
                                    .as_i64()
                                    .map(|h| Ok(h as u32))
                                    .unwrap_or(Err("probe-rs 清除断点需传入 address/symbol 或 handle".into()))
                            });
                        match addr_res.and_then(|a| daemon.probe_rs.clear_breakpoint(a)) {
                            Ok(()) => json_ok(json!({ "ok": true, "cleared": 1 })),
                            Err(e) => json_err("400 Bad Request", e),
                        }
                    } else {
                        let handle = v["handle"].as_i64().map(|h| h as i32);
                        match daemon.jlink.clear_breakpoint(handle) {
                            Ok(cleared) => json_ok(json!({ "ok": true, "cleared": cleared })),
                            Err(e) => json_err("400 Bad Request", e),
                        }
                    }
                }
                _ => match daemon.jlink.list_breakpoints() {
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
                        .and_then(|addr| daemon.jlink.set_watchpoint(addr, access, size))
                    {
                        Ok(wp) => json_ok(json!({ "ok": true, "watchpoint": wp })),
                        Err(e) => json_err("400 Bad Request", e),
                    }
                }
                "clear" => {
                    let slot = v["slot"].as_u64().map(|s| s as u32);
                    match daemon.jlink.clear_watchpoint(slot) {
                        Ok(cleared) => json_ok(json!({ "ok": true, "cleared": cleared })),
                        Err(e) => json_err("400 Bad Request", e),
                    }
                }
                _ => match daemon.jlink.list_watchpoints() {
                    Ok(wps) => json_ok(json!({ "watchpoints": wps })),
                    Err(e) => json_err("400 Bad Request", e),
                },
            }
        }
        ("POST", "/api/debug/step") => {
            let cfg = daemon.config.lock().unwrap().clone();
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
            let cfg = daemon.config.lock().unwrap().clone();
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
        Ok(status) if status["http_auth"].as_u64() == Some(1) => Ok(true),
        Ok(_) => Err(io::Error::other("本机仍在运行旧版采集服务，请关闭旧版后重试")),
        Err(_) => Ok(false),
    }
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

        // Trigger 4 rapid epoch bumps -> reset loop alert
        for n in 2..=5 {
            store.push("SYS".into(), None, None, format!("reset #{n}"), true);
        }
        assert_eq!(store.meta()["reset_loop_detected"], true);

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
}
