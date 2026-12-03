use serde::Serialize;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const IDLE_FLUSH_MS: u64 = 150;
const MAX_LINE_BYTES: usize = 65536;

/// Format raw binary bytes into compact fixed-width HEX + ASCII preview lines.
pub fn format_raw_hex_lines(bytes: &[u8]) -> Vec<String> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for chunk in bytes.chunks(32) {
        let mut hex = String::with_capacity(chunk.len() * 3 + 4);
        let mut ascii = String::with_capacity(chunk.len());
        hex.push_str("HEX");
        for &b in chunk {
            use std::fmt::Write;
            let _ = write!(hex, " {:02X}", b);
            if b.is_ascii_graphic() || b == b' ' {
                ascii.push(b as char);
            } else {
                ascii.push('.');
            }
        }
        out.push(format!("{hex}  | {ascii}"));
    }
    out
}

/// Strip ANSI CSI/OSC escape sequences so AI regexes and search work cleanly.
pub fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1B && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'[' => {
                    i += 2;
                    while i < bytes.len() && !(0x40..=0x7E).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                    continue;
                }
                b']' => {
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1B && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                _ => {
                    i += 2;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn valid_utf8_prefix_len(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(err) if err.error_len().is_none() => err.valid_up_to(),
        Err(_) => bytes.len(),
    }
}

fn clean_line_bytes(bytes: &[u8]) -> String {
    // Drop trailing \r and keep last segment if carriage return overwrote progress on same line.
    let mut trimmed = bytes;
    while trimmed.last() == Some(&b'\r') {
        trimmed = &trimmed[..trimmed.len() - 1];
    }
    let final_slice = match trimmed.iter().rposition(|&b| b == b'\r') {
        Some(pos) => &trimmed[pos + 1..],
        None => trimmed,
    };
    String::from_utf8_lossy(final_slice).into_owned()
}

pub struct LineFramer {
    pending: Vec<u8>,
    last_feed: Option<Instant>,
}

impl Default for LineFramer {
    fn default() -> Self {
        Self::new()
    }
}

impl LineFramer {
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            last_feed: None,
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut lines = Vec::new();
        if bytes.is_empty() {
            return lines;
        }
        self.last_feed = Some(Instant::now());
        for &b in bytes {
            if b == b'\n' {
                lines.push(clean_line_bytes(&self.pending));
                self.pending.clear();
            } else {
                self.pending.push(b);
                if self.pending.len() >= MAX_LINE_BYTES {
                    let cut = valid_utf8_prefix_len(&self.pending);
                    let cut = if cut == 0 { self.pending.len() } else { cut };
                    lines.push(clean_line_bytes(&self.pending[..cut]));
                    self.pending.drain(..cut);
                }
            }
        }
        if self.pending.is_empty() {
            self.last_feed = None;
        }
        lines
    }

    /// Flush incomplete line (e.g. `uart> ` prompt) after idle timeout, holding back incomplete trailing UTF-8 bytes.
    pub fn flush_if_idle(&mut self, idle: Duration) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        let elapsed = self.last_feed?.elapsed();
        if elapsed < idle {
            return None;
        }
        let valid = valid_utf8_prefix_len(&self.pending);
        if valid == 0 {
            // Only an incomplete trailing UTF-8 char; wait up to 2x idle before force-flushing.
            if elapsed < idle * 2 {
                return None;
            }
            return self.flush_now();
        }
        let line = clean_line_bytes(&self.pending[..valid]);
        self.pending.drain(..valid);
        if self.pending.is_empty() {
            self.last_feed = None;
        } else {
            self.last_feed = Some(Instant::now());
        }
        Some(line)
    }

    pub fn flush_now(&mut self) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        self.last_feed = None;
        let s = clean_line_bytes(&self.pending);
        self.pending.clear();
        Some(s)
    }
}

#[derive(Default)]
pub struct TelnetIacFilter {
    state: u8, // 0=normal, 1=got IAC(0xFF), 2=got cmd needing option byte, 3=in SB, 4=SB got IAC
}

impl TelnetIacFilter {
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        for &b in bytes {
            match self.state {
                0 => {
                    if b == 0xFF {
                        self.state = 1;
                    } else {
                        out.push(b);
                    }
                }
                1 => match b {
                    0xFF => {
                        out.push(0xFF);
                        self.state = 0;
                    }
                    251..=254 => self.state = 2, // WILL/WONT/DO/DONT + 1 option byte
                    250 => self.state = 3,       // SB ... IAC SE
                    _ => self.state = 0,
                },
                2 => self.state = 0,
                3 => {
                    if b == 0xFF {
                        self.state = 4;
                    }
                }
                4 => {
                    if b == 240 {
                        self.state = 0; // SE
                    } else if b != 0xFF {
                        self.state = 3;
                    }
                }
                _ => self.state = 0,
            }
        }
        out
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct UartConfig {
    pub port: String,
    pub baud: u32,
    pub data_bits: u8,
    pub parity: String,
    pub stop_bits: u8,
    pub dtr: bool,
    pub rts: bool,
    pub flow_control: String,
    pub raw_mode: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct UartStatus {
    pub active: bool,
    pub connected: bool,
    pub port: Option<String>,
    pub baud: u32,
    pub framing: String,
    pub dtr: bool,
    pub rts: bool,
    pub flow_control: String,
    pub raw_mode: bool,
    pub last_error: Option<String>,
}

pub enum StreamEvent {
    Line {
        source: String,
        channel: Option<u32>,
        channel_name: Option<String>,
        text: String,
    },
    Sys {
        text: String,
    },
}

enum UartCmd {
    Start(UartConfig, Option<Sender<Result<(), String>>>),
    Stop(Option<Sender<()>>),
    Flush,
    SetRawMode(bool),
    Write(Vec<u8>, Sender<Result<usize, String>>),
    SetLines {
        dtr: bool,
        rts: bool,
        reply: Sender<Result<(), String>>,
    },
    PulseReset {
        ms: u64,
        reply: Sender<Result<(), String>>,
    },
    Shutdown,
}

pub struct UartManager {
    tx: Sender<UartCmd>,
    status: Arc<Mutex<UartStatus>>,
}

impl UartManager {
    pub fn spawn(events: Sender<StreamEvent>) -> Self {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(UartStatus {
            active: false,
            connected: false,
            port: None,
            baud: 115200,
            framing: "8N1".into(),
            dtr: false,
            rts: false,
            flow_control: "none".into(),
            raw_mode: false,
            last_error: None,
        }));
        let shared = status.clone();
        thread::spawn(move || uart_actor(rx, events, shared));
        Self { tx, status }
    }

    pub fn status(&self) -> UartStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn start(&self, cfg: UartConfig) -> Result<(), String> {
        validate_com_name(&cfg.port)?;
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(UartCmd::Start(cfg, Some(rtx)))
            .map_err(|_| "串口线程已停止".to_owned())?;
        // Report immediate OS open error cleanly so UI/API knows if port is busy or missing.
        match rrx.recv_timeout(Duration::from_millis(600)) {
            Ok(Err(e)) => Err(e),
            _ => Ok(()),
        }
    }

    pub fn stop(&self) {
        let (rtx, rrx) = mpsc::channel();
        if self.tx.send(UartCmd::Stop(Some(rtx))).is_ok() {
            let _ = rrx.recv_timeout(Duration::from_millis(600));
        }
    }

    pub fn flush(&self) {
        let _ = self.tx.send(UartCmd::Flush);
    }

    pub fn set_raw_mode(&self, raw: bool) {
        let _ = self.tx.send(UartCmd::SetRawMode(raw));
    }

    pub fn write(&self, data: Vec<u8>) -> Result<usize, String> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(UartCmd::Write(data, rtx))
            .map_err(|_| "串口线程已停止".to_owned())?;
        rrx.recv().map_err(|_| "串口响应异常".to_owned())?
    }

    pub fn set_control_lines(&self, dtr: bool, rts: bool) -> Result<(), String> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(UartCmd::SetLines {
                dtr,
                rts,
                reply: rtx,
            })
            .map_err(|_| "串口线程已停止".to_owned())?;
        rrx.recv().map_err(|_| "串口响应异常".to_owned())?
    }

    pub fn pulse_reset(&self, ms: u64) -> Result<(), String> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(UartCmd::PulseReset { ms, reply: rtx })
            .map_err(|_| "串口线程已停止".to_owned())?;
        rrx.recv().map_err(|_| "串口响应异常".to_owned())?
    }
}

impl Drop for UartManager {
    fn drop(&mut self) {
        let _ = self.tx.send(UartCmd::Shutdown);
    }
}

pub fn validate_com_name(port: &str) -> Result<String, String> {
    let up = port.trim().to_ascii_uppercase();
    let valid = up
        .strip_prefix("COM")
        .and_then(|s| s.parse::<u16>().ok())
        .is_some_and(|n| n > 0 && format!("COM{n}") == up);
    if !valid {
        return Err("串口号应为 COM3 这样的格式".into());
    }
    Ok(up)
}

fn framing_string(cfg: &UartConfig) -> String {
    let p = cfg.parity.chars().next().unwrap_or('N').to_ascii_uppercase();
    format!("{}{}{}", cfg.data_bits, p, cfg.stop_bits)
}

fn uart_actor(rx: Receiver<UartCmd>, events: Sender<StreamEvent>, status: Arc<Mutex<UartStatus>>) {
    let mut cfg: Option<UartConfig> = None;
    let mut port_handle: Option<WinComPort> = None;
    let mut framer = LineFramer::new();
    let mut last_attempt = Instant::now() - Duration::from_secs(10);
    let mut last_error: Option<String> = None;
    let mut buf = [0u8; 4096];

    let sync_status =
        |cfg: &Option<UartConfig>, connected: bool, err: &Option<String>| {
            let mut s = status.lock().unwrap();
            s.active = cfg.is_some();
            s.connected = connected;
            s.port = cfg.as_ref().map(|c| c.port.clone());
            s.baud = cfg.as_ref().map_or(115200, |c| c.baud);
            s.framing = cfg
                .as_ref()
                .map(framing_string)
                .unwrap_or_else(|| "8N1".into());
            s.dtr = cfg.as_ref().is_some_and(|c| c.dtr);
            s.rts = cfg.as_ref().is_some_and(|c| c.rts);
            s.flow_control = cfg
                .as_ref()
                .map(|c| c.flow_control.clone())
                .unwrap_or_else(|| "none".into());
            s.raw_mode = cfg.as_ref().is_some_and(|c| c.raw_mode);
            s.last_error = err.clone();
        };

    loop {
        let mut pending_start_reply: Option<Sender<Result<(), String>>> = None;
        loop {
            match rx.try_recv() {
                Ok(UartCmd::Shutdown) => {
                    drop(port_handle.take());
                    return;
                }
                Ok(UartCmd::Stop(reply)) => {
                    if !cfg.as_ref().is_some_and(|c| c.raw_mode) {
                        if let Some(tail) = framer.flush_now() {
                            let _ = events.send(StreamEvent::Line {
                                source: "UART".into(),
                                channel: None,
                                channel_name: None,
                                text: tail,
                            });
                        }
                    }
                    drop(port_handle.take());
                    cfg = None;
                    last_error = None;
                    sync_status(&cfg, false, &last_error);
                    let _ = events.send(StreamEvent::Sys {
                        text: "UART 已停止".into(),
                    });
                    if let Some(r) = reply {
                        let _ = r.send(());
                    }
                }
                Ok(UartCmd::Flush) => {
                    if !cfg.as_ref().is_some_and(|c| c.raw_mode) {
                        if let Some(tail) = framer.flush_now() {
                            let _ = events.send(StreamEvent::Line {
                                source: "UART".into(),
                                channel: None,
                                channel_name: None,
                                text: tail,
                            });
                        }
                    }
                }
                Ok(UartCmd::SetRawMode(raw)) => {
                    if raw {
                        if let Some(tail) = framer.flush_now() {
                            let _ = events.send(StreamEvent::Line {
                                source: "UART".into(),
                                channel: None,
                                channel_name: None,
                                text: tail,
                            });
                        }
                    } else {
                        framer = LineFramer::new();
                    }
                    if let Some(c) = cfg.as_mut() {
                        c.raw_mode = raw;
                    }
                    sync_status(&cfg, port_handle.is_some(), &last_error);
                }
                Ok(UartCmd::Start(mut next_cfg, reply)) => {
                    next_cfg.port = next_cfg.port.trim().to_ascii_uppercase();
                    drop(port_handle.take());
                    framer = LineFramer::new();
                    cfg = Some(next_cfg);
                    last_attempt = Instant::now() - Duration::from_secs(10);
                    last_error = None;
                    sync_status(&cfg, false, &last_error);
                    pending_start_reply = reply;
                }
                Ok(UartCmd::Write(data, reply)) => {
                    let res = match port_handle.as_mut() {
                        Some(p) => p
                            .write_all_bytes(&data)
                            .map(|_| data.len())
                            .map_err(|e| format!("串口发送失败：{e}")),
                        None => Err("串口未连接".into()),
                    };
                    let _ = reply.send(res);
                }
                Ok(UartCmd::SetLines { dtr, rts, reply }) => {
                    let res = match port_handle.as_mut() {
                        Some(p) => {
                            let r = p
                                .set_dtr_rts(dtr, rts)
                                .map_err(|e| format!("设置 DTR/RTS 失败：{e}"));
                            if r.is_ok() {
                                if let Some(c) = cfg.as_mut() {
                                    c.dtr = dtr;
                                    c.rts = rts;
                                }
                                sync_status(&cfg, true, &last_error);
                            }
                            r
                        }
                        None => Err("串口未连接".into()),
                    };
                    let _ = reply.send(res);
                }
                Ok(UartCmd::PulseReset { ms, reply }) => {
                    let idle_dtr = cfg.as_ref().is_some_and(|c| c.dtr);
                    let idle_rts = cfg.as_ref().is_some_and(|c| c.rts);
                    let res = match port_handle.as_mut() {
                        Some(p) => {
                            let r = p
                                .set_dtr_rts(idle_dtr, !idle_rts)
                                .and_then(|_| {
                                    thread::sleep(Duration::from_millis(ms.clamp(10, 500)));
                                    p.set_dtr_rts(idle_dtr, idle_rts)
                                })
                                .map_err(|e| format!("串口复位脉冲失败：{e}"));
                            if r.is_ok() {
                                let _ = events.send(StreamEvent::Sys {
                                    text: format!("UART RTS 复位脉冲 ({ms}ms)"),
                                });
                            }
                            r
                        }
                        None => Err("串口未连接".into()),
                    };
                    let _ = reply.send(res);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }

        if let Some(ref c) = cfg {
            if port_handle.is_none() && last_attempt.elapsed() >= Duration::from_secs(2) {
                last_attempt = Instant::now();
                match WinComPort::open(c) {
                    Ok(p) => {
                        port_handle = Some(p);
                        last_error = None;
                        sync_status(&cfg, true, &last_error);
                        let _ = events.send(StreamEvent::Sys {
                            text: format!(
                                "UART 已连接 {} ({} {})",
                                c.port,
                                c.baud,
                                framing_string(c)
                            ),
                        });
                        if let Some(r) = pending_start_reply.take() {
                            let _ = r.send(Ok(()));
                        }
                    }
                    Err(e) => {
                        let msg = format!("UART 连接不可用 ({}) · {e}", c.port);
                        if last_error.as_ref() != Some(&msg) {
                            let _ = events.send(StreamEvent::Sys { text: msg.clone() });
                            last_error = Some(msg.clone());
                        }
                        sync_status(&cfg, false, &last_error);
                        if let Some(r) = pending_start_reply.take() {
                            let _ = r.send(Err(msg));
                        }
                    }
                }
            } else if let Some(r) = pending_start_reply.take() {
                let _ = r.send(Ok(()));
            }

            if let Some(p) = port_handle.as_mut() {
                match p.read_chunk(&mut buf) {
                    Ok(0) => {
                        if let Some(line) =
                            framer.flush_if_idle(Duration::from_millis(IDLE_FLUSH_MS))
                        {
                            let _ = events.send(StreamEvent::Line {
                                source: "UART".into(),
                                channel: None,
                                channel_name: None,
                                text: line,
                            });
                        }
                    }
                    Ok(n) => {
                        if c.raw_mode {
                            for line in format_raw_hex_lines(&buf[..n]) {
                                let _ = events.send(StreamEvent::Line {
                                    source: "UART".into(),
                                    channel: None,
                                    channel_name: None,
                                    text: line,
                                });
                            }
                        } else {
                            for line in framer.feed(&buf[..n]) {
                                let _ = events.send(StreamEvent::Line {
                                    source: "UART".into(),
                                    channel: None,
                                    channel_name: None,
                                    text: line,
                                });
                            }
                        }
                    }
                    Err(e) => {
                        if let Some(tail) = framer.flush_now() {
                            let _ = events.send(StreamEvent::Line {
                                source: "UART".into(),
                                channel: None,
                                channel_name: None,
                                text: tail,
                            });
                        }
                        drop(port_handle.take());
                        let msg = format!("UART 连接中断 ({}) · {e}", c.port);
                        let _ = events.send(StreamEvent::Sys { text: msg.clone() });
                        last_error = Some(msg);
                        sync_status(&cfg, false, &last_error);
                    }
                }
            } else {
                thread::sleep(Duration::from_millis(50));
            }
        } else {
            thread::sleep(Duration::from_millis(60));
        }
    }
}

#[cfg(windows)]
struct WinComPort {
    file: std::fs::File,
}

#[cfg(windows)]
impl WinComPort {
    fn open(cfg: &UartConfig) -> io::Result<Self> {
        use std::fs::OpenOptions;
        use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Devices::Communication::*;

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(format!(r"\\.\{}", cfg.port))?;
        let handle = file.as_raw_handle();
        let mut dcb = DCB {
            DCBlength: std::mem::size_of::<DCB>() as u32,
            ..Default::default()
        };
        let parity = match cfg.parity.to_ascii_uppercase().as_str() {
            "E" => "e",
            "O" => "o",
            _ => "n",
        };
        let dtr = if cfg.dtr { "on" } else { "off" };
        let (rts, octs) = if cfg.flow_control.eq_ignore_ascii_case("rtscts") {
            ("hs", "on")
        } else {
            (if cfg.rts { "on" } else { "off" }, "off")
        };
        let settings: Vec<u16> = format!(
            "baud={} parity={} data={} stop={} dtr={} rts={} octs={} odsr=off xon=off\0",
            cfg.baud, parity, cfg.data_bits, cfg.stop_bits, dtr, rts, octs
        )
        .encode_utf16()
        .collect();

        unsafe {
            if GetCommState(handle, &mut dcb) == 0
                || BuildCommDCBW(settings.as_ptr(), &mut dcb) == 0
                || SetCommState(handle, &dcb) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let timeouts = COMMTIMEOUTS {
                ReadIntervalTimeout: 10,
                ReadTotalTimeoutConstant: 25,
                WriteTotalTimeoutConstant: 500,
                ..Default::default()
            };
            if SetCommTimeouts(handle, &timeouts) == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(Self { file })
    }

    fn read_chunk(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }

    fn write_all_bytes(&mut self, data: &[u8]) -> io::Result<()> {
        self.file.write_all(data)?;
        self.file.flush()
    }

    fn set_dtr_rts(&mut self, dtr: bool, rts: bool) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Devices::Communication::{
            EscapeCommFunction, CLRDTR, CLRRTS, SETDTR, SETRTS,
        };
        let handle = self.file.as_raw_handle();
        unsafe {
            if EscapeCommFunction(handle, if dtr { SETDTR } else { CLRDTR }) == 0
                || EscapeCommFunction(handle, if rts { SETRTS } else { CLRRTS }) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

#[cfg(not(windows))]
struct WinComPort;

#[cfg(not(windows))]
impl WinComPort {
    fn open(_cfg: &UartConfig) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Windows COM required",
        ))
    }
    fn read_chunk(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Ok(0)
    }
    fn write_all_bytes(&mut self, _data: &[u8]) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "Windows COM required"))
    }
    fn set_dtr_rts(&mut self, _dtr: bool, _rts: bool) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "Windows COM required"))
    }
}

enum TelnetCmd {
    Start(u16, bool, Option<Sender<Result<(), String>>>),
    Stop(Option<Sender<()>>),
    Flush,
    SetRawMode(bool),
    Write(Vec<u8>, Sender<Result<usize, String>>),
    Shutdown,
}

#[derive(Clone, Debug, Serialize)]
pub struct TelnetStatus {
    pub active: bool,
    pub connected: bool,
    pub port: Option<u16>,
    pub raw_mode: bool,
    pub last_error: Option<String>,
}

pub struct TelnetRttManager {
    tx: Sender<TelnetCmd>,
    status: Arc<Mutex<TelnetStatus>>,
}

impl TelnetRttManager {
    pub fn spawn(events: Sender<StreamEvent>) -> Self {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(TelnetStatus {
            active: false,
            connected: false,
            port: None,
            raw_mode: false,
            last_error: None,
        }));
        let shared = status.clone();
        thread::spawn(move || telnet_actor(rx, events, shared));
        Self { tx, status }
    }

    pub fn status(&self) -> TelnetStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn start(&self, port: u16, raw_mode: bool) -> Result<(), String> {
        if port == 0 {
            return Err("RTT Telnet 端口无效".into());
        }
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(TelnetCmd::Start(port, raw_mode, Some(rtx)))
            .map_err(|_| "Telnet 线程已停止".to_owned())?;
        let _ = rrx.recv_timeout(Duration::from_millis(450));
        Ok(())
    }

    pub fn stop(&self) {
        let (rtx, rrx) = mpsc::channel();
        if self.tx.send(TelnetCmd::Stop(Some(rtx))).is_ok() {
            let _ = rrx.recv_timeout(Duration::from_millis(600));
        }
    }

    pub fn flush(&self) {
        let _ = self.tx.send(TelnetCmd::Flush);
    }

    pub fn set_raw_mode(&self, raw: bool) {
        let _ = self.tx.send(TelnetCmd::SetRawMode(raw));
    }

    pub fn write(&self, data: Vec<u8>) -> Result<usize, String> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(TelnetCmd::Write(data, rtx))
            .map_err(|_| "Telnet 线程已停止".to_owned())?;
        rrx.recv().map_err(|_| "Telnet 响应异常".to_owned())?
    }
}

impl Drop for TelnetRttManager {
    fn drop(&mut self) {
        let _ = self.tx.send(TelnetCmd::Shutdown);
    }
}

fn telnet_actor(rx: Receiver<TelnetCmd>, events: Sender<StreamEvent>, status: Arc<Mutex<TelnetStatus>>) {
    let mut target_port: Option<u16> = None;
    let mut raw_mode = false;
    let mut stream: Option<TcpStream> = None;
    let mut framer = LineFramer::new();
    let mut iac = TelnetIacFilter::default();
    let mut last_attempt = Instant::now() - Duration::from_secs(10);
    let mut last_error: Option<String> = None;
    let mut buf = [0u8; 8192];

    let sync_status =
        |port: Option<u16>, connected: bool, raw: bool, err: &Option<String>| {
            let mut s = status.lock().unwrap();
            s.active = port.is_some();
            s.connected = connected;
            s.port = port;
            s.raw_mode = raw;
            s.last_error = err.clone();
        };

    loop {
        let mut pending_start_reply: Option<Sender<Result<(), String>>> = None;
        loop {
            match rx.try_recv() {
                Ok(TelnetCmd::Shutdown) => {
                    drop(stream.take());
                    return;
                }
                Ok(TelnetCmd::Stop(reply)) => {
                    if !raw_mode {
                        if let Some(tail) = framer.flush_now() {
                            let _ = events.send(StreamEvent::Line {
                                source: "RTT".into(),
                                channel: Some(0),
                                channel_name: Some("Telnet".into()),
                                text: tail,
                            });
                        }
                    }
                    drop(stream.take());
                    target_port = None;
                    last_error = None;
                    sync_status(None, false, raw_mode, &last_error);
                    if let Some(r) = reply {
                        let _ = r.send(());
                    }
                }
                Ok(TelnetCmd::Flush) => {
                    if !raw_mode {
                        if let Some(tail) = framer.flush_now() {
                            let _ = events.send(StreamEvent::Line {
                                source: "RTT".into(),
                                channel: Some(0),
                                channel_name: Some("Telnet".into()),
                                text: tail,
                            });
                        }
                    }
                }
                Ok(TelnetCmd::SetRawMode(raw)) => {
                    if raw {
                        if let Some(tail) = framer.flush_now() {
                            let _ = events.send(StreamEvent::Line {
                                source: "RTT".into(),
                                channel: Some(0),
                                channel_name: Some("Telnet".into()),
                                text: tail,
                            });
                        }
                    } else {
                        framer = LineFramer::new();
                    }
                    raw_mode = raw;
                    sync_status(target_port, stream.is_some(), raw_mode, &last_error);
                }
                Ok(TelnetCmd::Start(port, raw, reply)) => {
                    drop(stream.take());
                    framer = LineFramer::new();
                    iac = TelnetIacFilter::default();
                    target_port = Some(port);
                    raw_mode = raw;
                    last_attempt = Instant::now() - Duration::from_secs(10);
                    last_error = None;
                    sync_status(target_port, false, raw_mode, &last_error);
                    pending_start_reply = reply;
                }
                Ok(TelnetCmd::Write(data, reply)) => {
                    let res = match stream.as_mut() {
                        Some(s) => s
                            .write_all(&data)
                            .and_then(|_| s.flush())
                            .map(|_| data.len())
                            .map_err(|e| format!("Telnet 发送失败：{e}")),
                        None => Err("RTT Telnet 未连接".into()),
                    };
                    let _ = reply.send(res);
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }

        if let Some(port) = target_port {
            if stream.is_none() && last_attempt.elapsed() >= Duration::from_secs(2) {
                last_attempt = Instant::now();
                match TcpStream::connect_timeout(
                    &(Ipv4Addr::LOCALHOST, port).into(),
                    Duration::from_millis(800),
                ) {
                    Ok(s) => {
                        let _ = s.set_read_timeout(Some(Duration::from_millis(25)));
                        let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
                        stream = Some(s);
                        last_error = None;
                        sync_status(target_port, true, raw_mode, &last_error);
                        let _ = events.send(StreamEvent::Sys {
                            text: format!("RTT Telnet 已连接 127.0.0.1:{port}"),
                        });
                        if let Some(r) = pending_start_reply.take() {
                            let _ = r.send(Ok(()));
                        }
                    }
                    Err(e) => {
                        let msg = format!("RTT Telnet 连接中断或不可用 (127.0.0.1:{port}) · {e}");
                        if last_error.as_ref() != Some(&msg) {
                            let _ = events.send(StreamEvent::Sys { text: msg.clone() });
                            last_error = Some(msg.clone());
                        }
                        sync_status(target_port, false, raw_mode, &last_error);
                        if let Some(r) = pending_start_reply.take() {
                            let _ = r.send(Err(msg));
                        }
                    }
                }
            } else if let Some(r) = pending_start_reply.take() {
                let _ = r.send(Ok(()));
            }

            if let Some(s) = stream.as_mut() {
                match s.read(&mut buf) {
                    Ok(0) => {
                        if !raw_mode {
                            if let Some(tail) = framer.flush_now() {
                                let _ = events.send(StreamEvent::Line {
                                    source: "RTT".into(),
                                    channel: Some(0),
                                    channel_name: Some("Telnet".into()),
                                    text: tail,
                                });
                            }
                        }
                        drop(stream.take());
                        let msg = format!("RTT Telnet 连接关闭 (127.0.0.1:{port})");
                        let _ = events.send(StreamEvent::Sys { text: msg.clone() });
                        last_error = Some(msg);
                        sync_status(target_port, false, raw_mode, &last_error);
                    }
                    Ok(n) => {
                        let clean = iac.feed(&buf[..n]);
                        if raw_mode {
                            for line in format_raw_hex_lines(&clean) {
                                let _ = events.send(StreamEvent::Line {
                                    source: "RTT".into(),
                                    channel: Some(0),
                                    channel_name: Some("Telnet".into()),
                                    text: line,
                                });
                            }
                        } else {
                            for line in framer.feed(&clean) {
                                let _ = events.send(StreamEvent::Line {
                                    source: "RTT".into(),
                                    channel: Some(0),
                                    channel_name: Some("Telnet".into()),
                                    text: line,
                                });
                            }
                        }
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::TimedOut
                            || e.kind() == io::ErrorKind::Interrupted =>
                    {
                        if !raw_mode {
                            if let Some(line) =
                                framer.flush_if_idle(Duration::from_millis(IDLE_FLUSH_MS))
                            {
                                let _ = events.send(StreamEvent::Line {
                                    source: "RTT".into(),
                                    channel: Some(0),
                                    channel_name: Some("Telnet".into()),
                                    text: line,
                                });
                            }
                        }
                    }
                    Err(e) => {
                        if !raw_mode {
                            if let Some(tail) = framer.flush_now() {
                                let _ = events.send(StreamEvent::Line {
                                    source: "RTT".into(),
                                    channel: Some(0),
                                    channel_name: Some("Telnet".into()),
                                    text: tail,
                                });
                            }
                        }
                        drop(stream.take());
                        let msg = format!("RTT Telnet 读取异常 · {e}");
                        let _ = events.send(StreamEvent::Sys { text: msg.clone() });
                        last_error = Some(msg);
                        sync_status(target_port, false, raw_mode, &last_error);
                    }
                }
            } else {
                thread::sleep(Duration::from_millis(50));
            }
        } else {
            thread::sleep(Duration::from_millis(60));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_color_codes() {
        let raw = "\x1b[32m[INFO]\x1b[0m sensor ok \x1b[1;31mERR\x1b[0m";
        assert_eq!(strip_ansi(raw), "[INFO] sensor ok ERR");
    }

    #[test]
    fn framer_splits_utf8_and_flushes_idle_prompt() {
        let mut framer = LineFramer::new();
        let lines = framer.feed("串口\r\nprompt> ".as_bytes());
        assert_eq!(lines, vec!["串口"]);
        assert_eq!(framer.flush_if_idle(Duration::from_millis(500)), None);
        thread::sleep(Duration::from_millis(20));
        assert_eq!(
            framer.flush_if_idle(Duration::from_millis(10)).as_deref(),
            Some("prompt> ")
        );
    }

    #[test]
    fn framer_holds_back_split_utf8_across_idle_flush() {
        let mut framer = LineFramer::new();
        let chinese = "你好".as_bytes(); // 6 bytes: [0..3] = '你', [3..6] = '好'
        assert!(framer.feed(&chinese[..4]).is_empty()); // '你' + 1st byte of '好'
        thread::sleep(Duration::from_millis(15));
        let first = framer.flush_if_idle(Duration::from_millis(10));
        assert_eq!(first.as_deref(), Some("你"));
        assert!(framer.feed(&chinese[4..]).is_empty());
        assert_eq!(framer.flush_now().as_deref(), Some("好"));
    }

    #[test]
    fn telnet_iac_filter_removes_negotiations() {
        let mut f = TelnetIacFilter::default();
        let raw = [0xFF, 0xFB, 0x01, b'H', b'i', 0xFF, 0xFA, 0x18, 0x00, 0xFF, 0xF0, b'!'];
        assert_eq!(f.feed(&raw), b"Hi!");
    }

    #[test]
    fn formats_raw_hex_with_ascii_preview() {
        let lines = format_raw_hex_lines(&[0x00, 0x00, 0x80, 0x7F, b'A', b'B']);
        assert_eq!(lines, vec!["HEX 00 00 80 7F 41 42  | ....AB"]);
        assert!(format_raw_hex_lines(&[]).is_empty());
    }
}
