use crate::discover::discover_jlink;
use crate::elf::{resolve_rtt_address, ElfSymbolizer, ResolvedLocation};
use crate::protection::{self, ProtectionReport};
use crate::{firmware, progress};
use libloading::{Library, Symbol};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

static FLASH_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn compute_file_sha256(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path).map_err(|e| format!("读取固件计算校验失败: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("读取固件校验失败: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

const HOST_USB_OR_IP: c_int = 3;
const TIF_JTAG: c_int = 0;
const TIF_SWD: c_int = 1;
const RTT_CMD_START: c_int = 0;
const RTT_CMD_STOP: c_int = 1;
const RTT_CMD_GETDESC: c_int = 2;
const RTT_CMD_GETNUMBUF: c_int = 3;
const RTT_DIR_UP: c_int = 0;
const RTT_DIR_DOWN: c_int = 1;
const MAX_BUF_SIZE: c_int = 336;
const MAX_CPU_REGS: usize = 256;

#[repr(C)]
#[derive(Clone)]
struct RawConnectInfo {
    serial_number: u32,
    connection: u8,
    usb_addr: u32,
    ip_addr: [u8; 16],
    time_ms: c_int,
    time_us: u64,
    hw_version: u32,
    mac_addr: [u8; 6],
    product: [c_char; 32],
    nickname: [c_char; 32],
    fw_string: [c_char; 112],
    is_dhcp_assigned_ip: c_char,
    is_dhcp_assigned_ip_valid: c_char,
    num_ip_connections: c_char,
    num_ip_connections_valid: c_char,
    padding: [u8; 34],
}

impl Default for RawConnectInfo {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
struct RawRttStart {
    config_block_address: u32,
    reserved: [u32; 3],
}

#[repr(C)]
struct RawRttBufDesc {
    buffer_index: i32,
    direction: u32,
    name: [c_char; 32],
    size_of_buffer: u32,
    flags: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct JLinkProbeInfo {
    pub serial_number: u32,
    pub connection: String,
    pub product: String,
    pub nickname: String,
    pub fw_string: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct RttChannelInfo {
    pub index: u32,
    pub direction: String,
    pub name: String,
    pub buffer_size: u32,
    pub flags: u32,
    pub mode: String,
}

pub fn decode_rtt_mode(flags: u32) -> &'static str {
    match flags & 0x3 {
        0 => "NO_BLOCK_SKIP",
        1 => "NO_BLOCK_TRIM",
        2 => "BLOCK_IF_FIFO_FULL",
        _ => "UNKNOWN",
    }
}

pub fn normalize_reset_mode(raw: Option<&str>) -> Result<String, String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok("normal".into()),
        Some(v) if v.eq_ignore_ascii_case("normal") => Ok("normal".into()),
        Some(v) if v.eq_ignore_ascii_case("core") => Ok("core".into()),
        Some(v) if v.eq_ignore_ascii_case("pin") => Ok("pin".into()),
        Some(other) => Err(format!("不支持的复位模式 `{other}`，仅支持 normal / core / pin")),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct JLinkStatus {
    pub connected: bool,
    pub rtt_active: bool,
    pub swo_active: bool,
    pub dll_path: Option<String>,
    pub serial_number: Option<u32>,
    pub device: Option<String>,
    pub interface: String,
    pub speed_khz: u32,
    pub rtt_address: Option<String>,
    pub up_channels: Vec<RttChannelInfo>,
    pub down_channels: Vec<RttChannelInfo>,
    pub last_error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BreakpointInfo {
    pub handle: i32,
    pub address: String,
    pub addr_u32: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct WatchpointInfo {
    pub slot: u32,
    pub address: String,
    pub addr_u32: u32,
    pub access: String,
    pub size_bytes: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct HaltWaitResult {
    pub halted: bool,
    pub timed_out: bool,
    pub pc: Option<String>,
    pub pc_location: Option<ResolvedLocation>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FlashResult {
    pub firmware_path: String,
    pub elf_path: Option<String>,
    pub rtt_address: Option<String>,
    pub bytes_written: i32,
    pub skipped_identical: bool,
    pub sha256: Option<String>,
    pub rtt_attached: bool,
    pub up_channels: Vec<RttChannelInfo>,
    pub down_channels: Vec<RttChannelInfo>,
    pub duration_ms: u64,
    pub protection: Option<ProtectionReport>,
}

#[derive(Clone, Debug, Serialize)]
pub struct StackFrameLocation {
    pub slot: String,
    pub location: ResolvedLocation,
}

#[derive(Clone, Debug, Serialize)]
pub struct TargetDiagnosis {
    pub halted: bool,
    pub auto_halted_for_sample: bool,
    pub kept_halted_on_fault: bool,
    pub arch_family: String,
    pub active_exception: Option<String>,
    pub reset_reason: Option<String>,
    pub registers: BTreeMap<String, String>,
    pub fault_registers: BTreeMap<String, String>,
    pub fault_hints: Vec<String>,
    pub pc_location: Option<ResolvedLocation>,
    pub lr_location: Option<ResolvedLocation>,
    pub exception_frame: Option<BTreeMap<String, String>>,
    pub exception_pc_location: Option<ResolvedLocation>,
    pub exception_lr_location: Option<ResolvedLocation>,
    pub stack_backtrace: Vec<StackFrameLocation>,
}

#[derive(Clone, Debug)]
pub struct JLinkConnectParams {
    pub jlink_dir: Option<String>,
    pub serial_number: Option<u32>,
    pub device: String,
    pub interface: String,
    pub speed_khz: u32,
    pub rtt_address: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct FlashParams {
    pub firmware_path: PathBuf,
    pub base_addr: u32,
    pub elf_path: Option<PathBuf>,
    pub map_path: Option<PathBuf>,
    pub explicit_rtt_addr: Option<u32>,
    pub force: bool,
    /// 芯片已加读保护时自动解除（会全片擦除）。
    pub unlock_protection: bool,
    /// 烧录并校验后加读保护 Level 1，随后断开调试器。
    pub lock_after: bool,
    pub connect: JLinkConnectParams,
}

pub enum JLinkEvent {
    Log {
        source: String,
        channel: Option<u32>,
        channel_name: Option<String>,
        bytes: Vec<u8>,
    },
    Sys {
        text: String,
    },
    Epoch {
        text: String,
    },
    /// 内核复位标志置位，且不是上位机触发的。
    CoreReset,
    ChannelsChanged {
        up: Vec<RttChannelInfo>,
        down: Vec<RttChannelInfo>,
    },
}

/// 已有连接能否直接用于新的烧录请求；不能时返回原因。不核对就会把固件烧到另一块板子上。
pub fn connection_mismatch(active: &JLinkConnectParams, want: &JLinkConnectParams) -> Option<String> {
    if !active.device.trim().eq_ignore_ascii_case(want.device.trim()) {
        return Some(format!("芯片型号 {} → {}", active.device, want.device));
    }
    if !active.interface.eq_ignore_ascii_case(&want.interface) {
        return Some(format!("调试接口 {} → {}", active.interface, want.interface));
    }
    if want.speed_khz != 0 && active.speed_khz != want.speed_khz {
        return Some(format!("接口速度 {} → {} kHz", active.speed_khz, want.speed_khz));
    }
    match want.serial_number {
        Some(sn) if sn > 0 && active.serial_number != Some(sn) => Some(format!(
            "探针序列号 {} → {sn}",
            active.serial_number.map_or("未知".to_owned(), |s| s.to_string())
        )),
        _ => None,
    }
}

/// 最近一次成功烧录的身份。.bin 没有自带地址，基址不同就是不同的烧录内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlashIdentity {
    device: String,
    base_addr: Option<u32>,
    sha256: String,
}

impl FlashIdentity {
    pub fn new(params: &FlashParams, sha256: Option<&String>) -> Option<Self> {
        let is_bin = params
            .firmware_path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("bin"));
        Some(Self {
            device: params.connect.device.trim().to_ascii_uppercase(),
            base_addr: is_bin.then_some(params.base_addr),
            sha256: sha256?.clone(),
        })
    }
}

/// 决定能否跳过擦写：既要与上次成功烧录的固件相同，也要回读确认芯片内容没被别的工具或换板改变。
pub fn can_skip_flash(
    force: bool,
    last: Option<&FlashIdentity>,
    wanted: Option<&FlashIdentity>,
    segments: &[firmware::Segment],
    read: impl FnMut(u32, usize) -> Result<Vec<u8>, String>,
) -> bool {
    !force && wanted.is_some() && last == wanted && firmware::matches_target(segments, read)
}

type FlashProgressCb = unsafe extern "C" fn(*const c_char, *const c_char, c_int);

unsafe extern "C" fn on_flash_progress(action: *const c_char, _prog: *const c_char, percent: c_int) {
    let stage = if action.is_null() {
        String::new()
    } else {
        CStr::from_ptr(action).to_string_lossy().trim().to_owned()
    };
    progress::update(&stage, u8::try_from(percent).ok());
}

struct DllApi {
    _lib: Library,
    dll_path: String,
    emu_get_list: unsafe extern "C" fn(c_int, *mut RawConnectInfo, c_int) -> c_int,
    emu_select_by_usb_sn: unsafe extern "C" fn(u32) -> c_int,
    select_usb: unsafe extern "C" fn(c_int) -> c_int,
    open_ex: unsafe extern "C" fn(
        Option<unsafe extern "C" fn(*const c_char)>,
        Option<unsafe extern "C" fn(*const c_char)>,
    ) -> *const c_char,
    close: unsafe extern "C" fn(),
    is_open: unsafe extern "C" fn() -> c_int,
    is_connected: unsafe extern "C" fn() -> c_int,
    device_get_index: unsafe extern "C" fn(*const c_char) -> c_int,
    tif_select: unsafe extern "C" fn(c_int) -> c_int,
    set_speed: unsafe extern "C" fn(u32),
    exec_command: unsafe extern "C" fn(*const c_char, *mut c_char, c_int) -> c_int,
    connect: unsafe extern "C" fn() -> c_int,
    reset: unsafe extern "C" fn() -> c_int,
    set_reset_delay: unsafe extern "C" fn(c_int),
    set_reset_type: Option<unsafe extern "C" fn(c_int) -> c_int>,
    clr_reset: Option<unsafe extern "C" fn()>,
    set_reset: Option<unsafe extern "C" fn()>,
    go: unsafe extern "C" fn(),
    halt: unsafe extern "C" fn() -> c_int,
    is_halted: unsafe extern "C" fn() -> c_int,
    get_register_list: unsafe extern "C" fn(*mut u32, c_int) -> c_int,
    get_register_name: unsafe extern "C" fn(u32) -> *const c_char,
    read_regs: unsafe extern "C" fn(*const u32, *mut u32, *mut u8, u32) -> c_int,
    read_mem_ex: unsafe extern "C" fn(u32, u32, *mut u8, u32) -> c_int,
    write_mem_ex: Option<unsafe extern "C" fn(u32, u32, *const u8, u32) -> c_int>,
    set_bp_ex: Option<unsafe extern "C" fn(u32, u32) -> c_int>,
    clr_bp_ex: Option<unsafe extern "C" fn(c_int) -> c_int>,
    step: Option<unsafe extern "C" fn() -> c_int>,
    swo_enable_target: Option<unsafe extern "C" fn(u32, u32, u32, u32) -> c_int>,
    swo_disable_target: Option<unsafe extern "C" fn(u32) -> c_int>,
    swo_read_stimulus: Option<unsafe extern "C" fn(c_int, *mut u8, u32) -> c_int>,
    set_flash_progress: Option<unsafe extern "C" fn(Option<FlashProgressCb>)>,
    set_unsecure_hook: Option<unsafe extern "C" fn(Option<UnsecureDialogCb>)>,
    download_file: unsafe extern "C" fn(*const c_char, u32) -> c_int,
    rtt_control: unsafe extern "C" fn(c_int, *mut c_void) -> c_int,
    rtt_read: unsafe extern "C" fn(c_int, *mut u8, c_int) -> c_int,
    rtt_write: unsafe extern "C" fn(c_int, *const u8, c_int) -> c_int,
}

type UnsecureDialogCb = unsafe extern "C" fn(*const c_char, *const c_char, u32) -> c_int;

/// 连接受保护的芯片时，DLL 会询问是否解锁（即全片擦除）。这里一律回答“否”：
/// 是否擦除只由用户的烧录选项决定，后台服务也不能被弹窗卡住。
unsafe extern "C" fn refuse_unsecure(_title: *const c_char, _msg: *const c_char, _flags: u32) -> c_int {
    const DLG_BUTTON_NO: c_int = 1 << 1;
    DLG_BUTTON_NO
}

unsafe extern "C" fn noop_log(_msg: *const c_char) {}

impl DllApi {
    fn load(custom_dir: Option<&str>) -> Result<Self, String> {
        let disc = discover_jlink(custom_dir);
        let dll_path = disc
            .dll_path
            .ok_or_else(|| "未检测到 SEGGER J-Link（缺少 JLink_x64.dll）。请在连接设置中指定 J-Link 安装目录或安装 SEGGER 驱动。".to_owned())?;
        unsafe {
            let lib = Library::new(&dll_path)
                .map_err(|e| format!("加载 JLink_x64.dll 失败 ({dll_path}): {e}"))?;
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let s: Symbol<$ty> = lib
                        .get($name)
                        .map_err(|e| format!("JLink_x64.dll 缺少导出符号 {}: {e}", String::from_utf8_lossy($name)))?;
                    *s
                }};
            }
            Ok(Self {
                emu_get_list: sym!(b"JLINKARM_EMU_GetList\0", unsafe extern "C" fn(c_int, *mut RawConnectInfo, c_int) -> c_int),
                emu_select_by_usb_sn: sym!(b"JLINKARM_EMU_SelectByUSBSN\0", unsafe extern "C" fn(u32) -> c_int),
                select_usb: sym!(b"JLINKARM_SelectUSB\0", unsafe extern "C" fn(c_int) -> c_int),
                open_ex: sym!(b"JLINKARM_OpenEx\0", unsafe extern "C" fn(Option<unsafe extern "C" fn(*const c_char)>, Option<unsafe extern "C" fn(*const c_char)>) -> *const c_char),
                close: sym!(b"JLINKARM_Close\0", unsafe extern "C" fn()),
                is_open: sym!(b"JLINKARM_IsOpen\0", unsafe extern "C" fn() -> c_int),
                is_connected: sym!(b"JLINKARM_IsConnected\0", unsafe extern "C" fn() -> c_int),
                device_get_index: sym!(b"JLINKARM_DEVICE_GetIndex\0", unsafe extern "C" fn(*const c_char) -> c_int),
                tif_select: sym!(b"JLINKARM_TIF_Select\0", unsafe extern "C" fn(c_int) -> c_int),
                set_speed: sym!(b"JLINKARM_SetSpeed\0", unsafe extern "C" fn(u32)),
                exec_command: sym!(b"JLINKARM_ExecCommand\0", unsafe extern "C" fn(*const c_char, *mut c_char, c_int) -> c_int),
                connect: sym!(b"JLINKARM_Connect\0", unsafe extern "C" fn() -> c_int),
                reset: sym!(b"JLINKARM_Reset\0", unsafe extern "C" fn() -> c_int),
                set_reset_delay: sym!(b"JLINKARM_SetResetDelay\0", unsafe extern "C" fn(c_int)),
                set_reset_type: lib
                    .get::<unsafe extern "C" fn(c_int) -> c_int>(b"JLINKARM_SetResetType\0")
                    .ok()
                    .map(|s| *s),
                clr_reset: lib
                    .get::<unsafe extern "C" fn()>(b"JLINKARM_ClrRESET\0")
                    .ok()
                    .map(|s| *s),
                set_reset: lib
                    .get::<unsafe extern "C" fn()>(b"JLINKARM_SetRESET\0")
                    .ok()
                    .map(|s| *s),
                go: sym!(b"JLINKARM_Go\0", unsafe extern "C" fn()),
                halt: sym!(b"JLINKARM_Halt\0", unsafe extern "C" fn() -> c_int),
                is_halted: sym!(b"JLINKARM_IsHalted\0", unsafe extern "C" fn() -> c_int),
                get_register_list: sym!(b"JLINKARM_GetRegisterList\0", unsafe extern "C" fn(*mut u32, c_int) -> c_int),
                get_register_name: sym!(b"JLINKARM_GetRegisterName\0", unsafe extern "C" fn(u32) -> *const c_char),
                read_regs: sym!(b"JLINKARM_ReadRegs\0", unsafe extern "C" fn(*const u32, *mut u32, *mut u8, u32) -> c_int),
                read_mem_ex: sym!(b"JLINKARM_ReadMemEx\0", unsafe extern "C" fn(u32, u32, *mut u8, u32) -> c_int),
                write_mem_ex: lib
                    .get::<unsafe extern "C" fn(u32, u32, *const u8, u32) -> c_int>(b"JLINKARM_WriteMemEx\0")
                    .ok()
                    .map(|s| *s),
                set_bp_ex: lib
                    .get::<unsafe extern "C" fn(u32, u32) -> c_int>(b"JLINKARM_SetBPEx\0")
                    .ok()
                    .map(|s| *s),
                clr_bp_ex: lib
                    .get::<unsafe extern "C" fn(c_int) -> c_int>(b"JLINKARM_ClrBPEx\0")
                    .ok()
                    .map(|s| *s),
                step: lib
                    .get::<unsafe extern "C" fn() -> c_int>(b"JLINKARM_Step\0")
                    .ok()
                    .map(|s| *s),
                swo_enable_target: lib
                    .get::<unsafe extern "C" fn(u32, u32, u32, u32) -> c_int>(b"JLINKARM_SWO_EnableTarget\0")
                    .ok()
                    .map(|s| *s),
                swo_disable_target: lib
                    .get::<unsafe extern "C" fn(u32) -> c_int>(b"JLINKARM_SWO_DisableTarget\0")
                    .ok()
                    .map(|s| *s),
                swo_read_stimulus: lib
                    .get::<unsafe extern "C" fn(c_int, *mut u8, u32) -> c_int>(b"JLINKARM_SWO_ReadStimulus\0")
                    .ok()
                    .map(|s| *s),
                set_flash_progress: lib
                    .get::<unsafe extern "C" fn(Option<FlashProgressCb>)>(b"JLINK_SetFlashProgProgressCallback\0")
                    .ok()
                    .map(|s| *s),
                set_unsecure_hook: lib
                    .get::<unsafe extern "C" fn(Option<UnsecureDialogCb>)>(b"JLINK_SetHookUnsecureDialog\0")
                    .ok()
                    .map(|s| *s),
                download_file: sym!(b"JLINK_DownloadFile\0", unsafe extern "C" fn(*const c_char, u32) -> c_int),
                rtt_control: sym!(b"JLINK_RTTERMINAL_Control\0", unsafe extern "C" fn(c_int, *mut c_void) -> c_int),
                rtt_read: sym!(b"JLINK_RTTERMINAL_Read\0", unsafe extern "C" fn(c_int, *mut u8, c_int) -> c_int),
                rtt_write: sym!(b"JLINK_RTTERMINAL_Write\0", unsafe extern "C" fn(c_int, *const u8, c_int) -> c_int),
                _lib: lib,
                dll_path,
            })
        }
    }

    fn list_probes(&self) -> Result<Vec<JLinkProbeInfo>, String> {
        unsafe {
            let count = (self.emu_get_list)(HOST_USB_OR_IP, std::ptr::null_mut(), 0);
            if count < 0 {
                return Err(format!("枚举 J-Link 失败 (code {count})"));
            }
            if count == 0 {
                return Ok(Vec::new());
            }
            let mut items = vec![RawConnectInfo::default(); count as usize];
            let found = (self.emu_get_list)(HOST_USB_OR_IP, items.as_mut_ptr(), count);
            if found < 0 {
                return Err(format!("读取 J-Link 列表失败 (code {found})"));
            }
            Ok(items
                .into_iter()
                .take(found as usize)
                .map(|raw| JLinkProbeInfo {
                    serial_number: raw.serial_number,
                    connection: if raw.connection == 1 { "USB".into() } else { "IP".into() },
                    product: c_buf_to_string(&raw.product),
                    nickname: c_buf_to_string(&raw.nickname),
                    fw_string: c_buf_to_string(&raw.fw_string),
                })
                .collect())
        }
    }

    fn exec_cmd(&self, cmd: &str) -> Result<i32, String> {
        let c_cmd = CString::new(cmd).map_err(|_| "命令包含空字节".to_owned())?;
        let mut err_buf = vec![0u8; MAX_BUF_SIZE as usize];
        let res = unsafe {
            (self.exec_command)(
                c_cmd.as_ptr(),
                err_buf.as_mut_ptr() as *mut c_char,
                MAX_BUF_SIZE,
            )
        };
        let end = err_buf.iter().position(|&b| b == 0).unwrap_or(err_buf.len());
        let err_msg = String::from_utf8_lossy(&err_buf[..end]).trim().to_owned();
        if !err_msg.is_empty() {
            return Err(err_msg);
        }
        Ok(res)
    }

    fn disable_dialogs(&self) {
        if let Some(set_hook) = self.set_unsecure_hook {
            unsafe { set_hook(Some(refuse_unsecure)) };
        }
        for cmd in [
            "SilentUpdateFW",
            "SuppressInfoUpdateFW",
            "SetBatchMode = 1",
            "HideDeviceSelection = 1",
            "SuppressControlPanel",
            "DisableInfoWinFlashDL",
            "DisableInfoWinFlashBPs",
        ] {
            let _ = self.exec_cmd(cmd);
        }
    }

    fn is_target_connected(&self) -> bool {
        unsafe { (self.is_open)() != 0 && (self.is_connected)() != 0 }
    }

    fn close_safely(&self) {
        unsafe {
            if (self.is_open)() != 0 {
                let _ = (self.rtt_control)(RTT_CMD_STOP, std::ptr::null_mut());
                (self.close)();
            }
        }
    }

    fn open_and_connect(&self, params: &JLinkConnectParams) -> Result<u32, String> {
        self.close_safely();

        let serial = match params.serial_number {
            Some(sn) if sn > 0 => sn,
            _ => {
                let probes = self.list_probes()?;
                if probes.is_empty() {
                    return Err("未检测到 J-Link 调试器，请检查 USB 连接或驱动。".into());
                }
                if probes.len() > 1 {
                    let list: Vec<_> = probes
                        .iter()
                        .map(|p| format!("{} ({})", p.serial_number, p.product))
                        .collect();
                    return Err(format!("检测到多个 J-Link 探针，请指定序列号：{}", list.join(", ")));
                }
                probes[0].serial_number
            }
        };

        let open_res: Result<(), String> = (|| {
            let sel = unsafe { (self.emu_select_by_usb_sn)(serial) };
            if sel < 0 {
                let fallback = unsafe { (self.select_usb)(0) };
                if fallback != 0 {
                    return Err(format!("未找到序列号为 {serial} 的 J-Link 探针"));
                }
            }
            let err_ptr = unsafe { (self.open_ex)(Some(noop_log), Some(noop_log)) };
            if !err_ptr.is_null() {
                let msg = unsafe { CStr::from_ptr(err_ptr) }
                    .to_string_lossy()
                    .trim()
                    .to_owned();
                if !msg.is_empty() {
                    return Err(friendly_jlink_error(&msg));
                }
            }
            self.disable_dialogs();

            let raw_device = params.device.trim();
            if raw_device.is_empty() {
                return Err("MCU 芯片型号不能为空（例如 STM32F407ZG 或 STM32F030C8）".into());
            }
            let device = self.resolve_device_name(raw_device)?;
            let tif = if params.interface.eq_ignore_ascii_case("JTAG") {
                TIF_JTAG
            } else {
                TIF_SWD
            };
            unsafe {
                if (self.tif_select)(tif) != 0 {
                    return Err(format!("切换调试接口 {} 失败", params.interface));
                }
                let speed = if params.speed_khz == 0 { 4000 } else { params.speed_khz.clamp(5, 50000) };
                (self.set_speed)(speed);
            }
            self.exec_cmd(&format!("Device = {device}"))
                .map_err(|e| friendly_jlink_error(&e))?;
            if !self.is_target_connected() {
                let conn_rc = unsafe { (self.connect)() };
                if conn_rc < 0 {
                    return Err(friendly_jlink_error(&format!("JLINKARM_Connect failed ({conn_rc})")));
                }
            }
            Ok(())
        })();

        if let Err(err) = open_res {
            self.close_safely();
            return Err(err);
        }
        Ok(serial)
    }

    fn resolve_device_name(&self, raw: &str) -> Result<String, String> {
        for cand in device_name_candidates(raw) {
            if let Ok(c_dev) = CString::new(cand.as_str()) {
                let idx = unsafe { (self.device_get_index)(c_dev.as_ptr()) };
                if idx > 0 {
                    return Ok(cand);
                }
            }
        }
        Err(format!(
            "J-Link 芯片库不支持型号：{raw}（提示：STM32 系列可尝试去掉封装后缀，如 STM32F407ZGT6 → STM32F407ZG）"
        ))
    }

    fn clear_rtt_magic_if_present(&self, block_addr: Option<u32>) {
        let Some(addr) = block_addr else { return };
        if let Ok(bytes) = self.read_mem_bytes(addr, 16) {
            if bytes.starts_with(b"SEGGER RTT") {
                let zeros = [0u8; 16];
                let _ = self.write_mem_with_width(addr, &zeros, 1);
            }
        }
    }

    fn wait_rtt_magic_ready(&self, block_addr: Option<u32>, timeout: Duration) {
        let Some(addr) = block_addr else { return };
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(bytes) = self.read_mem_bytes(addr, 24) {
                if bytes.len() >= 24 && bytes.starts_with(b"SEGGER RTT") {
                    // Let app_init() finish SEGGER_RTT_ConfigUpBuffer(1..) right after SEGGER_RTT_Init().
                    thread::sleep(Duration::from_millis(60));
                    return;
                }
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn start_rtt(&self, block_addr: Option<u32>) -> Result<(Vec<RttChannelInfo>, Vec<RttChannelInfo>), String> {
        let _ = unsafe { (self.rtt_control)(RTT_CMD_STOP, std::ptr::null_mut()) };
        let mut start_cfg = RawRttStart {
            config_block_address: block_addr.unwrap_or(0),
            reserved: [0; 3],
        };
        let cfg_ptr = if block_addr.is_some() {
            (&mut start_cfg as *mut RawRttStart) as *mut c_void
        } else {
            std::ptr::null_mut()
        };
        let rc = unsafe { (self.rtt_control)(RTT_CMD_START, cfg_ptr) };
        if rc < 0 {
            return Err(format!("启动 RTT 失败 (code {rc})"));
        }

        for _ in 0..40 {
            let mut dir_up = RTT_DIR_UP;
            let num_up = unsafe {
                (self.rtt_control)(
                    RTT_CMD_GETNUMBUF,
                    (&mut dir_up as *mut c_int) as *mut c_void,
                )
            };
            if num_up > 0 {
                let mut dir_down = RTT_DIR_DOWN;
                let num_down = unsafe {
                    (self.rtt_control)(
                        RTT_CMD_GETNUMBUF,
                        (&mut dir_down as *mut c_int) as *mut c_void,
                    )
                }
                .max(0);
                let up = self.collect_rtt_channels(num_up as u32, true);
                let down = self.collect_rtt_channels(num_down as u32, false);
                return Ok((up, down));
            }
            thread::sleep(Duration::from_millis(40));
        }

        Err("未找到 RTT 控制块（_SEGGER_RTT）。请确认固件已调用 SEGGER_RTT_Init 且未在启动前卡死，或提供 .axf/.elf 以精准定位控制块地址。".into())
    }

    fn collect_rtt_channels(&self, count: u32, up: bool) -> Vec<RttChannelInfo> {
        let mut out = Vec::with_capacity(count as usize);
        for idx in 0..count {
            let mut desc = RawRttBufDesc {
                buffer_index: idx as i32,
                direction: if up { 0 } else { 1 },
                name: [0; 32],
                size_of_buffer: 0,
                flags: 0,
            };
            let rc = unsafe {
                (self.rtt_control)(
                    RTT_CMD_GETDESC,
                    (&mut desc as *mut RawRttBufDesc) as *mut c_void,
                )
            };
            let name = if rc >= 0 {
                let raw = c_buf_to_string(&desc.name);
                if raw.is_empty() {
                    format!("ch{idx}")
                } else {
                    raw
                }
            } else {
                format!("ch{idx}")
            };
            let flags = if rc >= 0 { desc.flags } else { 0 };
            out.push(RttChannelInfo {
                index: idx,
                direction: if up { "up".into() } else { "down".into() },
                name,
                buffer_size: desc.size_of_buffer,
                flags,
                mode: decode_rtt_mode(flags).into(),
            });
        }
        out
    }

    fn drain_rtt_channel(&self, channel: u32) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        while out.len() < 256 * 1024 {
            let n = unsafe { (self.rtt_read)(channel as i32, buf.as_mut_ptr(), buf.len() as i32) };
            if n < 0 {
                return Err(format!("读取 RTT 通道 {channel} 失败 (code {n})"));
            }
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
        Ok(out)
    }

    fn write_rtt_channel(&self, channel: u32, data: &[u8]) -> Result<usize, String> {
        if data.is_empty() {
            return Ok(0);
        }
        let n = unsafe { (self.rtt_write)(channel as i32, data.as_ptr(), data.len() as i32) };
        if n < 0 {
            return Err(format!("写入 RTT 通道 {channel} 失败 (code {n})"));
        }
        Ok(n as usize)
    }

    fn try_recover_swd(&self) -> bool {
        unsafe {
            if (self.is_open)() == 0 {
                return false;
            }
            (self.connect)() >= 0
        }
    }

    fn is_stm32f2_f4_f7(device: &str) -> bool {
        let u = device.trim().to_ascii_uppercase();
        u.starts_with("STM32F2") || u.starts_with("STM32F4") || u.starts_with("STM32F7")
    }

    fn freeze_stm32_watchdogs(&self, device_hint: Option<&str>) {
        freeze_stm32_watchdogs(device_hint, &mut |a| self.read_mem_u32(a), &mut |a, v| {
            self.write_mem_u32(a, v)
        });
    }

    fn read_mem_with_width(&self, addr: u32, len: usize, width: u32) -> Result<Vec<u8>, String> {
        let clamped = len.clamp(1, 64 * 1024);
        let w = match width {
            1 | 2 | 4 => width,
            _ => 0,
        };
        let mut buf = vec![0u8; clamped];
        let mut n = unsafe { (self.read_mem_ex)(addr, clamped as u32, buf.as_mut_ptr(), w) };
        if n < 0 && self.try_recover_swd() {
            n = unsafe { (self.read_mem_ex)(addr, clamped as u32, buf.as_mut_ptr(), w) };
        }
        if n < 0 {
            return Err(format!("读取内存 0x{addr:08X} ({clamped}B) 失败 (code {n})"));
        }
        // 不同 DLL 版本的返回值可能按字节或按访问单元计数，读满时都应返回完整数据。
        let n = n as usize;
        if n.saturating_mul(w.max(1) as usize) != clamped {
            buf.truncate(n);
        }
        Ok(buf)
    }

    fn write_mem_with_width(&self, addr: u32, data: &[u8], width: u32) -> Result<usize, String> {
        if data.is_empty() {
            return Ok(0);
        }
        let func = self
            .write_mem_ex
            .ok_or_else(|| "当前 JLink_x64.dll 未导出 JLINKARM_WriteMemEx".to_owned())?;
        let w = match width {
            1 | 2 | 4 => width,
            _ => 0,
        };
        let n = unsafe { func(addr, data.len() as u32, data.as_ptr(), w) };
        if n < 0 {
            return Err(format!("写入内存 0x{addr:08X} ({}B) 失败 (code {n})", data.len()));
        }
        Ok(n as usize)
    }

    fn read_mem_bytes(&self, addr: u32, len: usize) -> Result<Vec<u8>, String> {
        self.read_mem_with_width(addr, len, 1)
    }

    fn read_mem_u32(&self, addr: u32) -> Result<u32, String> {
        let mut word = 0u32;
        let n = unsafe {
            (self.read_mem_ex)(addr, 4, (&mut word as *mut u32) as *mut u8, 4)
        };
        if n < 0 {
            return Err(format!("读取字 0x{addr:08X} 失败 (code {n})"));
        }
        Ok(word)
    }

    fn write_mem_u32(&self, addr: u32, value: u32) -> Result<(), String> {
        let bytes = value.to_le_bytes();
        self.write_mem_with_width(addr, &bytes, 4).map(|_| ())
    }

    fn read_current_pc(&self) -> Result<u32, String> {
        let regs = self.read_all_registers()?;
        for (name, val) in regs {
            let up = name.to_ascii_uppercase();
            if up == "R15 (PC)" || up == "PC" || up == "R15" {
                return Ok(val);
            }
        }
        Err("未找到 PC 寄存器".into())
    }

    fn set_breakpoint(&self, addr: u32) -> Result<BreakpointInfo, String> {
        let set_bp = self
            .set_bp_ex
            .ok_or_else(|| "当前 JLink_x64.dll 未导出 JLINKARM_SetBPEx".to_owned())?;
        let clean = addr & !1;
        let handle = unsafe { set_bp(clean, 0) };
        if handle <= 0 {
            return Err(format!("设置断点 0x{clean:08X} 失败 (code {handle})"));
        }
        Ok(BreakpointInfo {
            handle,
            address: format!("0x{clean:08X}"),
            addr_u32: clean,
        })
    }

    fn clear_breakpoint(&self, handle: i32) -> Result<(), String> {
        let clr_bp = self
            .clr_bp_ex
            .ok_or_else(|| "当前 JLink_x64.dll 未导出 JLINKARM_ClrBPEx".to_owned())?;
        let rc = unsafe { clr_bp(handle) };
        if rc < 0 {
            return Err(format!("清除断点 #{handle} 失败 (code {rc})"));
        }
        Ok(())
    }

    fn step_instruction(&self) -> Result<u32, String> {
        let halted = unsafe { (self.is_halted)() };
        if halted < 0 {
            return Err(format!("查询目标运行状态失败 (code {halted})"));
        }
        if halted == 0 {
            return Err("目标当前正在运行，请先执行暂停 (Halt) 或等待断点命中后再单步执行".into());
        }
        let step_fn = self
            .step
            .ok_or_else(|| "当前 JLink_x64.dll 未导出 JLINKARM_Step".to_owned())?;
        let rc = unsafe { step_fn() };
        if rc < 0 {
            return Err(format!("单步执行失败 (code {rc})"));
        }
        for _ in 0..10 {
            if unsafe { (self.is_halted)() } > 0 {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        self.read_current_pc()
    }

    /// CPUID 可读且实现者为 Arm、架构为 M-profile 时才轮询内核复位标志；
    /// 其他内核在该地址上可能是任意外设。
    fn is_cortex_m(&self) -> bool {
        self.read_mem_u32(0xE000_ED00).is_ok_and(is_cortex_m_cpuid)
    }

    fn start_swo(&self, cpu_freq_hz: u32, swo_freq_hz: u32, port_mask: u32) -> Result<(), String> {
        let enable_fn = self
            .swo_enable_target
            .ok_or_else(|| "当前 JLink_x64.dll 未导出 JLINKARM_SWO_EnableTarget".to_owned())?;
        let mask = if port_mask == 0 { 1 } else { port_mask };
        // Mode = 0 (UART / NRZ encoding, standard for Cortex-M SWO)
        let rc = unsafe { enable_fn(cpu_freq_hz, swo_freq_hz, 0, mask) };
        if rc < 0 {
            return Err(format!("启用 SWO 失败 (code {rc})"));
        }
        Ok(())
    }

    fn stop_swo(&self, port_mask: u32) -> Result<(), String> {
        if let Some(disable_fn) = self.swo_disable_target {
            let rc = unsafe { disable_fn(if port_mask == 0 { 0xFFFF_FFFF } else { port_mask }) };
            if rc < 0 {
                return Err(format!("停止 SWO 失败 (code {rc})"));
            }
        }
        Ok(())
    }

    fn drain_swo_port(&self, port: u32) -> Result<Vec<u8>, String> {
        let Some(read_fn) = self.swo_read_stimulus else {
            return Ok(Vec::new());
        };
        let mut buf = [0u8; 2048];
        let mut out = Vec::new();
        while out.len() < 64 * 1024 {
            let n = unsafe { read_fn(port as c_int, buf.as_mut_ptr(), buf.len() as u32) };
            if n <= 0 {
                break;
            }
            out.extend_from_slice(&buf[..n as usize]);
        }
        Ok(out)
    }

    fn set_target_power(&self, on: bool) -> Result<(), String> {
        let cmd = if on { "Power on" } else { "Power off" };
        let rc = self.exec_cmd(cmd)?;
        if rc < 0 {
            return Err(format!("控制 J-Link 5V 供电失败 ({cmd}, code {rc})"));
        }
        Ok(())
    }

    fn read_all_registers(&self) -> Result<Vec<(String, u32)>, String> {
        let mut ids = [0u32; MAX_CPU_REGS];
        let count = unsafe { (self.get_register_list)(ids.as_mut_ptr(), MAX_CPU_REGS as c_int) };
        if count <= 0 {
            return Err("无法读取 CPU 寄存器列表".into());
        }
        let n = count as usize;
        let mut vals = vec![0u32; n];
        let mut statuses = vec![0u8; n];
        let rc = unsafe {
            (self.read_regs)(
                ids.as_ptr(),
                vals.as_mut_ptr(),
                statuses.as_mut_ptr(),
                n as u32,
            )
        };
        if rc < 0 {
            return Err(format!("批量读取 CPU 寄存器失败 (code {rc})"));
        }
        let has_zero_status = statuses[..n].iter().any(|&s| s == 0);
        let mut out = Vec::with_capacity(n);
        let mut pc_val = None;
        let mut sp_val = None;
        let mut lr_val = None;
        for i in 0..n {
            if has_zero_status && statuses[i] != 0 {
                continue;
            }
            let idx = ids[i];
            let val = vals[i];
            let name_ptr = unsafe { (self.get_register_name)(idx) };
            let name = if name_ptr.is_null() {
                format!("R{idx}")
            } else {
                unsafe { CStr::from_ptr(name_ptr) }
                    .to_string_lossy()
                    .trim()
                    .to_owned()
            };
            let up = name.to_ascii_uppercase();
            if up == "R15 (PC)" || up == "PC" || up == "R15" {
                pc_val = Some(val);
            } else if up == "R13 (SP)" || up == "SP" || up == "MSP" {
                sp_val.get_or_insert(val);
            } else if up == "R14 (LR)" || up == "LR" || up == "R14" {
                lr_val.get_or_insert(val);
            }
            out.push((name, val));
        }
        if out.is_empty()
            || (pc_val == Some(0xDEAD_BEEF) && sp_val == Some(0xDEAD_BEEF) && lr_val == Some(0xDEAD_BEEF))
        {
            return Err("CPU 寄存器不可用 (0xDEADBEEF)：目标可能未暂停或 SWD 通信已中断，请尝试 Reset 或重新连接".into());
        }
        Ok(out)
    }

    fn flash_file(&self, path: &Path, base_addr: u32) -> Result<i32, String> {
        if !path.is_file() {
            return Err(format!("固件文件不存在：{}", path.display()));
        }
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mut temp_elf: Option<PathBuf> = None;
        let download_target = if ext == "axf" {
            // Copy .axf -> temp .elf so JLINK_DownloadFile recognizes ARM ELF format reliably.
            let seq = FLASH_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp = std::env::temp_dir().join(format!(
                "tracebench_flash_{}_{}.elf",
                std::process::id(),
                seq
            ));
            fs::copy(path, &tmp).map_err(|e| format!("准备临时 ELF 烧录文件失败：{e}"))?;
            temp_elf = Some(tmp.clone());
            tmp
        } else {
            path.to_path_buf()
        };

        let path_str = download_target
            .to_str()
            .ok_or_else(|| "固件路径包含非 UTF-8 字符".to_owned())?;
        let c_path = CString::new(path_str).map_err(|_| "路径含空字节".to_owned())?;

        // Reset and halt at vector 0 before erasing/programming flash so running firmware
        // (e.g. software-started IWDG, active DMA, or PLL clocks) cannot reset the MCU mid-flash.
        unsafe {
            (self.set_reset_delay)(10);
            if (self.reset)() < 0 && (self.is_halted)() == 0 {
                let _ = (self.halt)();
            }
        }
        let addr = if ext == "bin" { base_addr } else { 0 };
        let res = unsafe { (self.download_file)(c_path.as_ptr(), addr) };
        if let Some(tmp) = temp_elf {
            let _ = fs::remove_file(tmp);
        }
        if res < 0 {
            return Err(friendly_jlink_error(&format!("JLINK_DownloadFile failed (code {res})")));
        }
        Ok(res)
    }

    fn perform_reset(&self, mode: &str) -> Result<(), String> {
        let reset_type_code = match mode {
            "core" => 1,
            "pin" => 2,
            _ => 0,
        };
        unsafe {
            (self.set_reset_delay)(10);
            if let Some(set_type) = self.set_reset_type {
                let _ = set_type(reset_type_code);
            } else {
                let _ = self.exec_cmd(&format!("SetResetType = {reset_type_code}"));
            }
            let rc = (self.reset)();
            if let Some(set_type) = self.set_reset_type {
                let _ = set_type(0);
            } else {
                let _ = self.exec_cmd("SetResetType = 0");
            }
            if rc >= 0 {
                return Ok(());
            }
            if mode == "pin" {
                if let (Some(clr), Some(set)) = (self.clr_reset, self.set_reset) {
                    clr();
                    thread::sleep(Duration::from_millis(25));
                    set();
                    thread::sleep(Duration::from_millis(15));
                    let _ = (self.connect)();
                    return Ok(());
                }
            }
            Err(format!("复位目标失败 (mode={mode}, code {rc})"))
        }
    }

    fn diagnose(
        &self,
        elf_path: Option<&Path>,
        device_hint: Option<&str>,
    ) -> Result<TargetDiagnosis, String> {
        struct AutoResumeGuard<'a> {
            go: unsafe extern "C" fn(),
            should_resume: bool,
            _marker: std::marker::PhantomData<&'a ()>,
        }
        impl<'a> Drop for AutoResumeGuard<'a> {
            fn drop(&mut self) {
                if self.should_resume {
                    unsafe {
                        (self.go)();
                    }
                }
            }
        }

        if !self.is_target_connected() && !self.try_recover_swd() {
            return Err("J-Link 未连接目标芯片，请先连接或烧录。".into());
        }
        // 符号表较大时加载要上百毫秒，必须赶在暂停 CPU 之前完成。
        let symbolizer = elf_path.filter(|p| p.is_file()).and_then(|p| ElfSymbolizer::load(p).ok());
        let mut was_halted = unsafe { (self.is_halted)() };
        if was_halted < 0 && self.try_recover_swd() {
            was_halted = unsafe { (self.is_halted)() };
        }
        if was_halted < 0 {
            return Err(format!("查询目标运行状态失败 (code {was_halted})"));
        }
        let mut auto_halted = false;
        if was_halted == 0 {
            unsafe {
                let _ = (self.halt)();
            }
            thread::sleep(Duration::from_millis(20));
            auto_halted = true;
        }
        let mut resume_guard = AutoResumeGuard {
            go: self.go,
            should_resume: auto_halted,
            _marker: std::marker::PhantomData,
        };

        let reg_pairs = match self.read_all_registers() {
            Ok(pairs) => pairs,
            Err(first_err) => {
                // Recover once if J-Link cached `is_connected() == 1` over a dropped SWD link.
                if self.try_recover_swd() {
                    if unsafe { (self.is_halted)() } == 0 {
                        unsafe {
                            let _ = (self.halt)();
                        }
                        thread::sleep(Duration::from_millis(20));
                        auto_halted = true;
                        resume_guard.should_resume = true;
                    }
                    self.read_all_registers().map_err(|_| first_err)?
                } else {
                    return Err(first_err);
                }
            }
        };
        self.freeze_stm32_watchdogs(device_hint);
        let mut registers = BTreeMap::new();
        let mut by_upper: BTreeMap<String, u32> = BTreeMap::new();
        for (name, val) in &reg_pairs {
            registers.insert(name.clone(), format!("0x{val:08X}"));
            by_upper.insert(name.to_ascii_uppercase(), *val);
        }
        let diag = analyze_cortex_m(
            CoreSample {
                registers,
                by_upper,
                symbolizer: symbolizer.as_ref(),
                device_hint,
                was_halted: was_halted > 0,
                auto_halted,
            },
            &mut |addr, len, width| {
                if width == 4 && len == 4 {
                    self.read_mem_u32(addr).map(|w| w.to_le_bytes().to_vec())
                } else {
                    self.read_mem_with_width(addr, len, width)
                }
            },
        );
        resume_guard.should_resume = auto_halted && !diag.kept_halted_on_fault;
        Ok(diag)
    }
}

/// 暂停态下采集到的核心寄存器，以及解释它们所需的上下文。
pub struct CoreSample<'a> {
    pub registers: BTreeMap<String, String>,
    /// 名称统一为大写，至少应包含 PC / LR / MSP / PSP / XPSR。
    pub by_upper: BTreeMap<String, u32>,
    pub symbolizer: Option<&'a ElfSymbolizer>,
    pub device_hint: Option<&'a str>,
    pub was_halted: bool,
    pub auto_halted: bool,
}

/// 解码 Cortex-M 异常现场，J-Link 与 probe-rs 后端共用。`read(addr, len, width)` 读取目标内存。
pub fn analyze_cortex_m(
    sample: CoreSample<'_>,
    read: &mut dyn FnMut(u32, usize, u32) -> Result<Vec<u8>, String>,
) -> TargetDiagnosis {
    let CoreSample {
        registers,
        by_upper,
        symbolizer,
        device_hint,
        was_halted,
        auto_halted,
    } = sample;
    let pc = find_reg(&by_upper, &["R15 (PC)", "PC", "R15"]).unwrap_or(0);
    let lr = find_reg(&by_upper, &["R14 (LR)", "LR", "R14"]).unwrap_or(0);
    let msp = find_reg(&by_upper, &["MSP"]).or_else(|| find_reg(&by_upper, &["R13 (SP)", "SP"]));
    let psp = find_reg(&by_upper, &["PSP"]);
    let xpsr = find_reg(&by_upper, &["XPSR"]).unwrap_or(0);

    let cpuid = read_u32(read, 0xE000_ED00).ok();
    let icsr = read_u32(read, 0xE000_ED04).ok();
    let is_v6m = cpuid
        .map(|id| ((id >> 16) & 0xF) == 0xC)
        .unwrap_or(false);
    let arch_family = match cpuid {
        Some(id) => {
            let part = (id >> 4) & 0xFFF;
            match part {
                0xC20 => "Cortex-M0 (ARMv6-M)".into(),
                0xC60 => "Cortex-M0+ (ARMv6-M)".into(),
                0xC23 => "Cortex-M3 (ARMv7-M)".into(),
                0xC24 => "Cortex-M4 (ARMv7E-M)".into(),
                0xC27 => "Cortex-M7 (ARMv7E-M)".into(),
                0xD20 => "Cortex-M23 (ARMv8-M)".into(),
                0xD21 => "Cortex-M33 (ARMv8-M)".into(),
                _ => format!("ARM Cortex (CPUID=0x{id:08X})"),
            }
        }
        None => "Unknown ARM Core".into(),
    };

    let vect_active = icsr
        .map(|v| v & 0x1FF)
        .unwrap_or(xpsr & 0x1FF);
    let active_exception = match vect_active {
        0 => None,
        2 => Some("NMI".into()),
        3 => Some("HardFault".into()),
        4 => Some("MemManage".into()),
        5 => Some("BusFault".into()),
        6 => Some("UsageFault".into()),
        11 => Some("SVCall".into()),
        14 => Some("PendSV".into()),
        15 => Some("SysTick".into()),
        n if n >= 16 => Some(format!("IRQ#{}", n - 16)),
        n => Some(format!("Exception#{n}")),
    };

    let mut fault_registers = BTreeMap::new();
    let mut fault_hints = Vec::new();
    if let Some(id) = cpuid {
        fault_registers.insert("CPUID".into(), format!("0x{id:08X}"));
    }
    if let Some(v) = icsr {
        fault_registers.insert("ICSR".into(), format!("0x{v:08X}"));
    }

    if is_v6m {
        fault_hints.push("ARMv6-M (Cortex-M0/M0+) 无 CFSR/HFSR 故障寄存器，已改用异常栈帧 (MSP/PSP) + 符号表定位。".into());
    } else {
        if let Ok(cfsr) = read_u32(read, 0xE000_ED28) {
            fault_registers.insert("CFSR".into(), format!("0x{cfsr:08X}"));
            decode_cfsr(cfsr, &mut fault_hints);
            if cfsr != 0 && !matches!(vect_active, 2..=6) {
                fault_hints.push("CFSR 是粘滞标志：当前不在故障异常中，上述原因可能来自更早已处理的故障".into());
            }
        }
        if let Ok(hfsr) = read_u32(read, 0xE000_ED2C) {
            fault_registers.insert("HFSR".into(), format!("0x{hfsr:08X}"));
            if hfsr & (1 << 30) != 0 {
                fault_hints.push("HFSR.FORCED: 可配置故障升级为 HardFault".into());
            }
            if hfsr & (1 << 1) != 0 {
                fault_hints.push("HFSR.VECTTBL: 取向量表时发生总线故障".into());
            }
        }
        if let Ok(dfsr) = read_u32(read, 0xE000_ED30) {
            fault_registers.insert("DFSR".into(), format!("0x{dfsr:08X}"));
            if dfsr & (1 << 2) != 0 {
                fault_hints.push("DFSR.DWTTRAP: 由 DWT 硬件数据观察点触发暂停".into());
            } else if dfsr & (1 << 1) != 0 {
                fault_hints.push("DFSR.BKPT: 由断点指令/硬件断点触发暂停".into());
            } else if dfsr & (1 << 3) != 0 {
                fault_hints.push("DFSR.VCATCH: 由 Vector Catch 触发暂停".into());
            }
        }
        if let Ok(mmfar) = read_u32(read, 0xE000_ED34) {
            fault_registers.insert("MMFAR".into(), format!("0x{mmfar:08X}"));
        }
        if let Ok(bfar) = read_u32(read, 0xE000_ED38) {
            fault_registers.insert("BFAR".into(), format!("0x{bfar:08X}"));
        }
    }

    let reset_reason = device_hint
        .map(str::to_ascii_uppercase)
        .filter(|d| d.starts_with("STM32F4") || d.starts_with("STM32F2") || d.starts_with("STM32F7"))
        .and_then(|_| read_u32(read, 0x4002_3874).ok())
        .and_then(decode_stm32f4_rcc_csr);

    let pc_location = symbolizer.map(|s| s.resolve(pc, false));
    let lr_location = symbolizer.map(|s| s.resolve(lr, true));

    let mut exception_frame = None;
    let mut exception_pc_location = None;
    let mut exception_lr_location = None;
    let mut active_sp_for_scan = msp.or(psp).unwrap_or(0);

    // If inside exception (EXC_RETURN bit2 chooses PSP vs MSP), extract the 8-word stacked frame.
    if vect_active != 0 && (lr & 0xFFFF_FFE0) == 0xFFFF_FFE0 {
        let use_psp = (lr & 0x04) != 0;
        let sp_opt = if use_psp { psp } else { msp };
        if let Some(exc_sp) = sp_opt {
            active_sp_for_scan = exc_sp.saturating_add(32);
            if let Ok(raw) = read(exc_sp, 32, 1) {
                if raw.len() == 32 {
                    let word = |idx: usize| -> u32 {
                        u32::from_le_bytes([
                            raw[idx * 4],
                            raw[idx * 4 + 1],
                            raw[idx * 4 + 2],
                            raw[idx * 4 + 3],
                        ])
                    };
                    let mut frame = BTreeMap::new();
                    frame.insert("SP_SOURCE".into(), if use_psp { "PSP" } else { "MSP" }.into());
                    frame.insert("FRAME_ADDR".into(), format!("0x{exc_sp:08X}"));
                    frame.insert("R0".into(), format!("0x{:08X}", word(0)));
                    frame.insert("R1".into(), format!("0x{:08X}", word(1)));
                    frame.insert("R2".into(), format!("0x{:08X}", word(2)));
                    frame.insert("R3".into(), format!("0x{:08X}", word(3)));
                    frame.insert("R12".into(), format!("0x{:08X}", word(4)));
                    let stacked_lr = word(5);
                    let stacked_pc = word(6);
                    frame.insert("LR".into(), format!("0x{stacked_lr:08X}"));
                    frame.insert("PC".into(), format!("0x{stacked_pc:08X}"));
                    frame.insert("xPSR".into(), format!("0x{:08X}", word(7)));
                    if let Some(sym) = symbolizer {
                        exception_pc_location = Some(sym.resolve(stacked_pc, false));
                        exception_lr_location = Some(sym.resolve(stacked_lr, true));
                    }
                    exception_frame = Some(frame);
                }
            }
        }
    }

    // Scan up to 128 bytes of stack for plausible Thumb code pointers (works across SRAM/CCMRAM/DTCM/QSPI).
    let mut stack_backtrace = Vec::new();
    if active_sp_for_scan != 0 && (active_sp_for_scan & 0x3) == 0 {
        if let (Some(sym), Ok(stack_bytes)) =
            (symbolizer, read(active_sp_for_scan, 128, 1))
        {
            for (i, chunk) in stack_bytes.chunks_exact(4).enumerate() {
                let val = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                // Cortex-M Thumb return addresses have LSB = 1; validate directly against ELF executable sections.
                if (val & 1) == 1 && val > 1 && sym.is_code_address(val) {
                    stack_backtrace.push(StackFrameLocation {
                        slot: format!("SP+0x{:02X}", i * 4),
                        location: sym.resolve(val, true),
                    });
                    if stack_backtrace.len() >= 12 {
                        break;
                    }
                }
            }
        }
    }

    let in_fault_exception = matches!(vect_active, 2..=6);
    let kept_halted_on_fault = auto_halted && in_fault_exception;
    if kept_halted_on_fault {
        fault_hints.push("目标正处于异常中断中，已保持暂停态 (Halted) 以便继续抓取现场或执行 Go/Reset。".into());
    }

    TargetDiagnosis {
        halted: was_halted || kept_halted_on_fault,
        auto_halted_for_sample: auto_halted,
        kept_halted_on_fault,
        arch_family,
        active_exception,
        reset_reason,
        registers,
        fault_registers,
        fault_hints,
        pc_location,
        lr_location,
        exception_frame,
        exception_pc_location,
        exception_lr_location,
        stack_backtrace,
    }
}

fn read_u32(
    read: &mut dyn FnMut(u32, usize, u32) -> Result<Vec<u8>, String>,
    addr: u32,
) -> Result<u32, String> {
    let bytes = read(addr, 4, 4)?;
    <[u8; 4]>::try_from(bytes.as_slice())
        .map(u32::from_le_bytes)
        .map_err(|_| format!("读取字 0x{addr:08X} 长度不足"))
}

fn decode_stm32f4_rcc_csr(csr: u32) -> Option<String> {
    let mut flags = Vec::new();
    if csr & (1 << 31) != 0 { flags.push("LPWR (低功耗复位)"); }
    if csr & (1 << 30) != 0 { flags.push("WWDG (窗口看门狗复位)"); }
    if csr & (1 << 29) != 0 { flags.push("IWDG (独立看门狗复位)"); }
    if csr & (1 << 28) != 0 { flags.push("SFT (软件复位)"); }
    if csr & (1 << 27) != 0 { flags.push("POR/PDR (上电/掉电复位)"); }
    if csr & (1 << 26) != 0 { flags.push("PIN (NRST 引脚复位)"); }
    if csr & (1 << 25) != 0 { flags.push("BOR (欠压复位)"); }
    if flags.is_empty() { None } else { Some(flags.join(" + ")) }
}

pub fn is_cortex_m_cpuid(cpuid: u32) -> bool {
    (cpuid >> 24) == 0x41 && matches!((cpuid >> 4) & 0xFFF, 0xC20..=0xC6F | 0xD20..=0xD2F)
}

/// DHCSR.S_RESET_ST：自上次读取以来内核发生过复位（读后自动清零）。
pub const DHCSR: u32 = 0xE000_EDF0;
pub const DHCSR_S_RESET_ST: u32 = 1 << 25;
/// 上位机自己触发的复位在这段时间内会留下同样的标志，需要忽略。
pub const HOST_RESET_GRACE: Duration = Duration::from_millis(1500);

type ReadWord<'a> = &'a mut dyn FnMut(u32) -> Result<u32, String>;
type WriteWord<'a> = &'a mut dyn FnMut(u32, u32) -> Result<(), String>;

/// 在空闲的 DWT 比较器上设置观察点，J-Link 与 probe-rs 后端共用。
pub fn dwt_set_watchpoint(
    read: ReadWord<'_>,
    write: WriteWord<'_>,
    used_slots: &[u32],
    addr: u32,
    access: &str,
    size_bytes: u32,
) -> Result<WatchpointInfo, String> {
    let cpuid = read(0xE000_ED00)?;
    if !is_cortex_m_cpuid(cpuid) {
        return Err("硬件观察点仅支持 Cortex-M 内核".into());
    }
    let is_v8m = matches!((cpuid >> 4) & 0xFFF, 0xD20..=0xD2F);
    let (mask, func_val, norm_access) = encode_dwt_watchpoint(addr, access, size_bytes, is_v8m)?;
    // 置位 CoreDebug.DEMCR.TRCENA (bit 24)，DWT 才会响应。
    let demcr = read(0xE000_EDFC)?;
    write(0xE000_EDFC, demcr | (1 << 24))?;
    let num_comp = (read(0xE000_1000)? >> 28) & 0xF;
    if num_comp == 0 {
        return Err("当前目标核 DWT 模块未实现硬件观察点比较器 (NUMCOMP=0)".into());
    }
    let slot = (0..num_comp)
        .find(|s| !used_slots.contains(s))
        .ok_or_else(|| format!("无空闲 DWT 观察点槽位 (上限 {num_comp})"))?;
    let base = 0xE000_1020 + slot * 16;
    // 先关闭比较器，写好地址/掩码后再使能。
    write(base + 8, 0)?;
    write(base, addr)?;
    if !is_v8m {
        write(base + 4, mask)?;
    }
    write(base + 8, func_val)?;
    Ok(WatchpointInfo {
        slot,
        address: format!("0x{addr:08X}"),
        addr_u32: addr,
        access: norm_access.into(),
        size_bytes,
    })
}

/// Prevent STM32F2/F4/F7 IWDG/WWDG hardware timers from resetting the MCU while halted in a debugger.
pub fn freeze_stm32_watchdogs(device_hint: Option<&str>, read: ReadWord<'_>, write: WriteWord<'_>) {
    if !device_hint.is_some_and(DllApi::is_stm32f2_f4_f7) {
        return;
    }
    const DBGMCU_APB1_FZ: u32 = 0xE004_2008;
    const DBG_WWDG_STOP: u32 = 1 << 11;
    const DBG_IWDG_STOP: u32 = 1 << 12;
    let mask = DBG_WWDG_STOP | DBG_IWDG_STOP;
    if let Ok(cur) = read(DBGMCU_APB1_FZ) {
        if (cur & mask) != mask {
            let _ = write(DBGMCU_APB1_FZ, cur | mask);
        }
    }
}

pub fn dwt_clear_watchpoint(write: WriteWord<'_>, slot: u32) -> Result<(), String> {
    write(0xE000_1020 + slot * 16 + 8, 0)
}

pub fn encode_dwt_watchpoint(
    addr: u32,
    access: &str,
    size_bytes: u32,
    is_v8m: bool,
) -> Result<(u32, u32, &'static str), String> {
    let (mask, size_bits) = match size_bytes {
        1 => (0u32, 0u32),
        2 => {
            if is_v8m && (addr & 1) != 0 {
                return Err(format!("ARMv8-M 2 字节观察点地址必须 2 字节对齐: 0x{addr:08X}"));
            }
            (1u32, 1u32)
        }
        4 => {
            if is_v8m && (addr & 3) != 0 {
                return Err(format!("ARMv8-M 4 字节观察点地址必须 4 字节对齐: 0x{addr:08X}"));
            }
            (2u32, 2u32)
        }
        other => return Err(format!("不支持的观察点大小 {other}（仅支持 1/2/4 字节）")),
    };
    let acc_clean = access.trim().to_ascii_lowercase();
    // ARMv8-M DWT_FUNCTION.MATCH: 0b0100 任意访问 / 0b0101 写 / 0b0110 读，ACTION=0b01 触发暂停。
    let (norm, func_code) = match acc_clean.as_str() {
        "r" | "read" => ("read", if is_v8m { 0x16 } else { 5 }),
        "w" | "write" => ("write", if is_v8m { 0x15 } else { 6 }),
        "rw" | "readwrite" | "all" | "" => ("rw", if is_v8m { 0x14 } else { 7 }),
        other => return Err(format!("不支持的观察点访问模式 `{other}`（仅支持 read/write/rw）")),
    };
    let func_reg = func_code | (size_bits << 10);
    Ok((mask, func_reg, norm))
}

fn device_name_candidates(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let mut out = Vec::new();
    let mut push = |s: String| {
        if !s.is_empty() && !out.iter().any(|x: &String| x.eq_ignore_ascii_case(&s)) {
            out.push(s);
        }
    };
    push(trimmed.to_owned());
    let upper = trimmed.to_ascii_uppercase();
    push(upper.clone());

    // Handle STM32/GD32/AT32/Keil package+temp suffixes like STM32F407ZGT6 / STM32F407ZGTx -> STM32F407ZG.
    if upper.len() >= 10 {
        let bytes = upper.as_bytes();
        let last = bytes[bytes.len() - 1];
        let prev = bytes[bytes.len() - 2];
        if (last.is_ascii_digit() || last == b'X') && prev.is_ascii_alphabetic() {
            push(upper[..upper.len() - 2].to_owned());
        }
    }
    if upper.len() >= 9 && upper.ends_with('X') {
        push(upper[..upper.len() - 1].to_owned());
    }
    out
}

fn find_reg(map: &BTreeMap<String, u32>, keys: &[&str]) -> Option<u32> {
    for k in keys {
        if let Some(v) = map.get(&k.to_ascii_uppercase()) {
            return Some(*v);
        }
    }
    None
}

fn decode_cfsr(cfsr: u32, hints: &mut Vec<String>) {
    let bits = [
        (0, "IACCVIOL: 指令访问违例"),
        (1, "DACCVIOL: 数据访问违例"),
        (3, "MUNSTKERR: 异常返回出栈 MemManage 错误"),
        (4, "MSTKERR: 异常压栈 MemManage 错误"),
        (7, "MMARVALID: MMFAR 地址有效"),
        (8, "IBUSERR: 指令总线错误"),
        (9, "PRECISERR: 精确数据总线错误 (查 BFAR / 压栈 PC)"),
        (10, "IMPRECISERR: 非精确数据总线错误"),
        (15, "BFARVALID: BFAR 地址有效"),
        (16, "UNDEFINSTR: 执行未定义指令"),
        (17, "INVSTATE: 非法 EPSR 状态 (如丢失 Thumb 位)"),
        (18, "INVPC: 非法 EXC_RETURN/PC 加载"),
        (19, "NOCP: 访问未使能协处理器 (如 FPU)"),
        (24, "UNALIGNED: 非对齐内存访问"),
        (25, "DIVBYZERO: 除以零故障"),
    ];
    for (bit, msg) in bits {
        if (cfsr & (1 << bit)) != 0 {
            hints.push(msg.into());
        }
    }
}

fn c_buf_to_string(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).trim().to_owned()
}

fn friendly_jlink_error(msg: &str) -> String {
    let low = msg.to_ascii_lowercase();
    if low.contains("cannot connect to j-link") || low.contains("no emulator") {
        format!("未检测到 J-Link 调试器（请确认 USB 与驱动）：{msg}")
    } else if low.contains("already open") {
        format!("J-Link 已被其他程序占用（如 Keil 调试或 RTT Viewer）：{msg}")
    } else if low.contains("vcc") || low.contains("no power") {
        format!("目标板未上电或 VTref 电压异常：{msg}")
    } else if low.contains("unspecified error") || low.contains("-1") {
        format!("目标连接失败（请检查 SWD 接线、供电、复位及芯片型号）：{msg}")
    } else {
        msg.to_owned()
    }
}

pub fn list_probes(custom_dir: Option<&str>) -> Result<Vec<JLinkProbeInfo>, String> {
    let api = DllApi::load(custom_dir)?;
    api.list_probes()
}

fn warn_blocking_channels(channels: &[RttChannelInfo], events: &Sender<JLinkEvent>) {
    for ch in channels {
        if (ch.flags & 0x3) == 2 {
            let _ = events.send(JLinkEvent::Sys {
                text: format!(
                    "⚠ RTT {} 通道 #{} ({}) 配置为 BLOCK_IF_FIFO_FULL (flags=2)：若上位机断开读取，目标固件可能阻塞",
                    ch.direction, ch.index, ch.name
                ),
            });
        }
    }
}

enum Command {
    ListProbes {
        custom_dir: Option<String>,
        reply: Sender<Result<Vec<JLinkProbeInfo>, String>>,
    },
    Connect {
        params: JLinkConnectParams,
        reply: Sender<Result<JLinkStatus, String>>,
    },
    Disconnect {
        reply: Sender<Result<(), String>>,
    },
    WriteRtt {
        channel: u32,
        data: Vec<u8>,
        reply: Sender<Result<usize, String>>,
    },
    Flash {
        params: FlashParams,
        reply: Sender<Result<FlashResult, String>>,
    },
    Reset {
        halt: bool,
        reset_mode: String,
        reply: Sender<Result<(), String>>,
    },
    Halt {
        reply: Sender<Result<(), String>>,
    },
    Go {
        reply: Sender<Result<(), String>>,
    },
    Diagnose {
        elf_path: Option<PathBuf>,
        reply: Sender<Result<TargetDiagnosis, String>>,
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
    SetBreakpoint {
        addr: u32,
        reply: Sender<Result<BreakpointInfo, String>>,
    },
    ClearBreakpoint {
        handle: Option<i32>,
        reply: Sender<Result<usize, String>>,
    },
    ListBreakpoints {
        reply: Sender<Vec<BreakpointInfo>>,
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
        reply: Sender<Vec<WatchpointInfo>>,
    },
    Step {
        elf_path: Option<PathBuf>,
        reply: Sender<Result<HaltWaitResult, String>>,
    },
    WaitForHalt {
        timeout_ms: u64,
        elf_path: Option<PathBuf>,
        reply: Sender<Result<HaltWaitResult, String>>,
    },
    StartSwo {
        cpu_freq_hz: u32,
        swo_freq_hz: u32,
        port_mask: u32,
        reply: Sender<Result<(), String>>,
    },
    StopSwo {
        port_mask: u32,
        reply: Sender<Result<(), String>>,
    },
    SetPower {
        on: bool,
        reply: Sender<Result<(), String>>,
    },
    SamplePc {
        elf_path: Option<PathBuf>,
        reply: Sender<Result<Option<ResolvedLocation>, String>>,
    },
    Shutdown,
}

pub struct JLinkManager {
    tx: Sender<Command>,
    status: Arc<Mutex<JLinkStatus>>,
}

impl JLinkManager {
    pub fn spawn(events: Sender<JLinkEvent>) -> Self {
        let (tx, rx) = mpsc::channel();
        let status = Arc::new(Mutex::new(JLinkStatus {
            connected: false,
            rtt_active: false,
            swo_active: false,
            dll_path: None,
            serial_number: None,
            device: None,
            interface: "SWD".into(),
            speed_khz: 4000,
            rtt_address: None,
            up_channels: Vec::new(),
            down_channels: Vec::new(),
            last_error: None,
        }));
        let shared = status.clone();
        thread::spawn(move || actor_loop(rx, events, shared));
        Self { tx, status }
    }

    pub fn status(&self) -> JLinkStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn list_probes(&self, custom_dir: Option<String>) -> Result<Vec<JLinkProbeInfo>, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::ListProbes {
                custom_dir,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn connect(&self, params: JLinkConnectParams) -> Result<JLinkStatus, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::Connect {
                params,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn disconnect(&self) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::Disconnect { reply: reply_tx })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn write_rtt(&self, channel: u32, data: Vec<u8>) -> Result<usize, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::WriteRtt {
                channel,
                data,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn flash_and_run(&self, params: FlashParams) -> Result<FlashResult, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::Flash {
                params,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn reset(&self, halt: bool, reset_mode: Option<&str>) -> Result<(), String> {
        let mode = normalize_reset_mode(reset_mode)?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::Reset {
                halt,
                reset_mode: mode,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn halt(&self) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::Halt { reply: reply_tx })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn go(&self) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::Go { reply: reply_tx })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn diagnose(&self, elf_path: Option<PathBuf>) -> Result<TargetDiagnosis, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::Diagnose {
                elf_path,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn read_mem(&self, addr: u32, len: usize, width: u32) -> Result<Vec<u8>, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::ReadMem {
                addr,
                len,
                width,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn write_mem(&self, addr: u32, data: Vec<u8>, width: u32) -> Result<usize, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::WriteMem {
                addr,
                data,
                width,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn set_breakpoint(&self, addr: u32) -> Result<BreakpointInfo, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::SetBreakpoint {
                addr,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn clear_breakpoint(&self, handle: Option<i32>) -> Result<usize, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::ClearBreakpoint {
                handle,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn list_breakpoints(&self) -> Result<Vec<BreakpointInfo>, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::ListBreakpoints { reply: reply_tx })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx.recv().map_err(|_| "J-Link 响应通道异常".to_owned())
    }

    pub fn set_watchpoint(
        &self,
        addr: u32,
        access: &str,
        size_bytes: u32,
    ) -> Result<WatchpointInfo, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::SetWatchpoint {
                addr,
                access: access.to_owned(),
                size_bytes,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn clear_watchpoint(&self, slot: Option<u32>) -> Result<usize, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::ClearWatchpoint {
                slot,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn list_watchpoints(&self) -> Result<Vec<WatchpointInfo>, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::ListWatchpoints { reply: reply_tx })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx.recv().map_err(|_| "J-Link 响应通道异常".to_owned())
    }

    pub fn step(&self, elf_path: Option<PathBuf>) -> Result<HaltWaitResult, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::Step {
                elf_path,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn wait_for_halt(
        &self,
        timeout_ms: u64,
        elf_path: Option<PathBuf>,
    ) -> Result<HaltWaitResult, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::WaitForHalt {
                timeout_ms,
                elf_path,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn start_swo(
        &self,
        cpu_freq_hz: u32,
        swo_freq_hz: u32,
        port_mask: u32,
    ) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::StartSwo {
                cpu_freq_hz,
                swo_freq_hz,
                port_mask,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn stop_swo(&self, port_mask: u32) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::StopSwo {
                port_mask,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn set_target_power(&self, on: bool) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::SetPower {
                on,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }

    pub fn sample_pc(&self, elf_path: Option<PathBuf>) -> Result<Option<ResolvedLocation>, String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(Command::SamplePc {
                elf_path,
                reply: reply_tx,
            })
            .map_err(|_| "J-Link 服务线程已停止".to_owned())?;
        reply_rx
            .recv()
            .map_err(|_| "J-Link 响应通道异常".to_owned())?
    }
}

impl Drop for JLinkManager {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
    }
}

struct ProtectionTarget<'a> {
    api: &'a DllApi,
    connect: JLinkConnectParams,
}

impl protection::Target for ProtectionTarget<'_> {
    fn read32(&mut self, addr: u32) -> Result<u32, String> {
        self.api.read_mem_u32(addr)
    }
    fn write32(&mut self, addr: u32, value: u32) -> Result<(), String> {
        self.api.write_mem_u32(addr, value)
    }
    fn write16(&mut self, addr: u32, value: u16) -> Result<(), String> {
        self.api.write_mem_with_width(addr, &value.to_le_bytes(), 2).map(|_| ())
    }
    fn read_flash(&mut self, addr: u32, len: usize) -> Result<Vec<u8>, String> {
        self.api.read_mem_with_width(addr, len, 0)
    }
    fn reset_halt(&mut self) -> Result<(), String> {
        unsafe {
            (self.api.set_reset_delay)(10);
            if (self.api.reset)() >= 0 || (self.api.halt)() == 0 {
                return Ok(());
            }
        }
        Err("复位并暂停芯片失败".into())
    }
    fn reopen(&mut self) -> Result<(), String> {
        self.api.open_and_connect(&self.connect).map(|_| ())
    }
}

fn actor_loop(rx: Receiver<Command>, events: Sender<JLinkEvent>, status: Arc<Mutex<JLinkStatus>>) {
    struct PendingHaltWait {
        deadline: Instant,
        elf_path: Option<PathBuf>,
        reply: Sender<Result<HaltWaitResult, String>>,
    }

    struct State {
        api: Option<DllApi>,
        active_params: Option<JLinkConnectParams>,
        serial: Option<u32>,
        rtt_active: bool,
        swo_active: bool,
        swo_port_mask: u32,
        up_channels: Vec<RttChannelInfo>,
        down_channels: Vec<RttChannelInfo>,
        breakpoints: Vec<BreakpointInfo>,
        watchpoints: Vec<WatchpointInfo>,
        last_flash: Option<FlashIdentity>,
        cortex_m: Option<bool>,
        last_core_poll: Instant,
        last_host_reset: Instant,
        pending_halt_waits: Vec<PendingHaltWait>,
        last_reconnect: Instant,
        consecutive_errors: u32,
        rtt_scan_attempts: u32,
        last_error: Option<String>,
    }

    let mut st = State {
        api: None,
        active_params: None,
        serial: None,
        rtt_active: false,
        swo_active: false,
        swo_port_mask: 0,
        up_channels: Vec::new(),
        down_channels: Vec::new(),
        breakpoints: Vec::new(),
        watchpoints: Vec::new(),
        last_flash: None,
        cortex_m: None,
        last_core_poll: Instant::now(),
        last_host_reset: Instant::now(),
        pending_halt_waits: Vec::new(),
        last_reconnect: Instant::now() - Duration::from_secs(10),
        consecutive_errors: 0,
        rtt_scan_attempts: 0,
        last_error: None,
    };

    let sync_status = |st: &State| {
        let mut s = status.lock().unwrap();
        s.connected = st
            .api
            .as_ref()
            .is_some_and(DllApi::is_target_connected);
        s.rtt_active = st.rtt_active;
        s.swo_active = st.swo_active;
        s.dll_path = st.api.as_ref().map(|a| a.dll_path.clone());
        s.serial_number = st.serial;
        s.device = st.active_params.as_ref().map(|p| p.device.clone());
        s.interface = st
            .active_params
            .as_ref()
            .map(|p| p.interface.clone())
            .unwrap_or_else(|| "SWD".into());
        s.speed_khz = st.active_params.as_ref().map_or(4000, |p| p.speed_khz);
        s.rtt_address = st
            .active_params
            .as_ref()
            .and_then(|p| p.rtt_address)
            .map(|a| format!("0x{a:08X}"));
        s.up_channels = st.up_channels.clone();
        s.down_channels = st.down_channels.clone();
        s.last_error = st.last_error.clone();
        s.clone()
    };

    let disconnect_inner = |st: &mut State| {
        if let Some(api) = st.api.as_ref() {
            if st.swo_active {
                let _ = api.stop_swo(st.swo_port_mask);
            }
            api.close_safely();
        }
        st.active_params = None;
        st.serial = None;
        st.rtt_active = false;
        st.swo_active = false;
        st.swo_port_mask = 0;
        st.up_channels.clear();
        st.down_channels.clear();
        st.breakpoints.clear();
        st.watchpoints.clear();
        st.last_flash = None;
        st.cortex_m = None;
        for w in st.pending_halt_waits.drain(..) {
            let _ = w.reply.send(Err("J-Link 已断开连接".into()));
        }
        st.rtt_scan_attempts = 0;
    };

    let connect_inner = |st: &mut State, params: &JLinkConnectParams| -> Result<JLinkStatus, String> {
        let need_reload = st.api.is_none() || params.jlink_dir.is_some();
        if need_reload {
            if let Some(old) = st.api.take() {
                old.close_safely();
            }
            st.api = Some(DllApi::load(params.jlink_dir.as_deref())?);
        }
        let api = st.api.as_ref().unwrap();
        let sn = api.open_and_connect(params)?;
        st.serial = Some(sn);
        st.active_params = Some(params.clone());
        // 重新打开探针后，旧会话的断点/观察点和烧录记录都不再可信。
        st.breakpoints.clear();
        st.watchpoints.clear();
        st.last_flash = None;
        st.cortex_m = None;
        st.last_host_reset = Instant::now();
        st.consecutive_errors = 0;
        st.rtt_scan_attempts = 0;

        match api.start_rtt(params.rtt_address) {
            Ok((up, down)) => {
                st.rtt_active = true;
                st.up_channels = up.clone();
                st.down_channels = down.clone();
                st.last_error = None;
                let _ = events.send(JLinkEvent::ChannelsChanged {
                    up: up.clone(),
                    down: down.clone(),
                });
                let _ = events.send(JLinkEvent::Sys {
                    text: format!(
                        "J-Link ({sn}) 已直连 {} · Up {} / Down {} 通道",
                        params.device,
                        up.len(),
                        down.len()
                    ),
                });
                warn_blocking_channels(&up, &events);
                warn_blocking_channels(&down, &events);
            }
            Err(err) => {
                st.rtt_active = false;
                st.up_channels.clear();
                st.down_channels.clear();
                st.last_error = Some(err.clone());
                let _ = events.send(JLinkEvent::Sys {
                    text: format!("J-Link 已连接 {}，但未就绪 RTT：{err}", params.device),
                });
            }
        }
        Ok(sync_status(st))
    };

    loop {
        let timeout = if st.rtt_active || st.swo_active {
            Duration::from_millis(8)
        } else if !st.pending_halt_waits.is_empty() {
            Duration::from_millis(20)
        } else {
            Duration::from_millis(80)
        };
        match rx.recv_timeout(timeout) {
            Ok(Command::Shutdown) => {
                disconnect_inner(&mut st);
                break;
            }
            Ok(Command::ListProbes { custom_dir, reply }) => {
                let res = (|| -> Result<Vec<JLinkProbeInfo>, String> {
                    if let Some(api) = st.api.as_ref() {
                        return api.list_probes();
                    }
                    let loaded = DllApi::load(custom_dir.as_deref())?;
                    let probes = loaded.list_probes();
                    st.api = Some(loaded);
                    probes
                })();
                let _ = reply.send(res);
            }
            Ok(Command::Connect { params, reply }) => {
                let res = connect_inner(&mut st, &params);
                if let Err(ref e) = res {
                    st.last_error = Some(e.clone());
                    sync_status(&st);
                }
                let _ = reply.send(res);
            }
            Ok(Command::Disconnect { reply }) => {
                disconnect_inner(&mut st);
                st.last_error = None;
                sync_status(&st);
                let _ = events.send(JLinkEvent::Sys {
                    text: "J-Link 已断开".into(),
                });
                let _ = reply.send(Ok(()));
            }
            Ok(Command::WriteRtt {
                channel,
                data,
                reply,
            }) => {
                let res = match st.api.as_ref() {
                    Some(api) if st.rtt_active => api.write_rtt_channel(channel, &data),
                    _ => Err("RTT 尚未连接".into()),
                };
                let _ = reply.send(res);
            }
            Ok(Command::Reset {
                halt,
                reset_mode,
                reply,
            }) => {
                let res = if let Some(api) = st.api.as_ref().filter(|a| a.is_target_connected()) {
                    unsafe {
                        let _ = (api.rtt_control)(RTT_CMD_STOP, std::ptr::null_mut());
                    }
                    st.rtt_active = false;
                    match api.perform_reset(&reset_mode) {
                        Err(err) => Err(err),
                        Ok(()) => {
                            st.consecutive_errors = 0;
                            st.rtt_scan_attempts = 0;
                            st.last_host_reset = Instant::now();
                            // 此刻 CPU 停在复位向量：先切分 Epoch 再放行，启动日志才会全部落入新一轮。
                            let _ = events.send(JLinkEvent::Epoch {
                                text: format!(
                                    "=== TARGET RESET ({reset_mode}) & {} ===",
                                    if halt { "HALT" } else { "RUN" }
                                ),
                            });
                            if !halt {
                                let reset_rtt = st.active_params.as_ref().and_then(|p| p.rtt_address);
                                api.clear_rtt_magic_if_present(reset_rtt);
                                unsafe {
                                    (api.go)();
                                }
                                if let Some(params) = st.active_params.as_ref() {
                                    api.wait_rtt_magic_ready(
                                        params.rtt_address,
                                        Duration::from_millis(1600),
                                    );
                                    match api.start_rtt(params.rtt_address) {
                                        Ok((up, down)) => {
                                            st.rtt_active = true;
                                            st.up_channels = up.clone();
                                            st.down_channels = down.clone();
                                            st.last_error = None;
                                            let _ = events.send(JLinkEvent::ChannelsChanged {
                                                up: st.up_channels.clone(),
                                                down: st.down_channels.clone(),
                                            });
                                            warn_blocking_channels(&up, &events);
                                            warn_blocking_channels(&down, &events);
                                        }
                                        Err(err) => {
                                            st.rtt_active = false;
                                            st.last_error = Some(err.clone());
                                        }
                                    }
                                }
                            }
                            sync_status(&st);
                            Ok(())
                        }
                    }
                } else {
                    Err("J-Link 未连接目标".into())
                };
                let _ = reply.send(res);
            }
            Ok(Command::Halt { reply }) => {
                let device_hint = st.active_params.as_ref().map(|p| p.device.clone());
                let res = match st.api.as_ref() {
                    Some(api) if api.is_target_connected() => {
                        let rc = unsafe { (api.halt)() };
                        if rc == 0 {
                            api.freeze_stm32_watchdogs(device_hint.as_deref());
                            Ok(())
                        } else {
                            Err(format!("暂停目标失败 (code {rc})"))
                        }
                    }
                    _ => Err("J-Link 未连接目标".into()),
                };
                let _ = reply.send(res);
            }
            Ok(Command::Go { reply }) => {
                let res = match st.api.as_ref() {
                    Some(api) if api.is_target_connected() => unsafe {
                        (api.go)();
                        Ok(())
                    },
                    _ => Err("J-Link 未连接目标".into()),
                };
                let _ = reply.send(res);
            }
            Ok(Command::Diagnose { elf_path, reply }) => {
                let device_hint = st.active_params.as_ref().map(|p| p.device.as_str());
                let res = match st.api.as_ref() {
                    Some(api) => api.diagnose(elf_path.as_deref(), device_hint),
                    None => Err("J-Link 尚未初始化".into()),
                };
                let _ = reply.send(res);
            }
            Ok(Command::ReadMem {
                addr,
                len,
                width,
                reply,
            }) => {
                let res = match st.api.as_ref().filter(|a| a.is_target_connected()) {
                    Some(api) => api.read_mem_with_width(addr, len, width),
                    None => Err("J-Link 未连接目标".into()),
                };
                let _ = reply.send(res);
            }
            Ok(Command::WriteMem {
                addr,
                data,
                width,
                reply,
            }) => {
                let res = match st.api.as_ref().filter(|a| a.is_target_connected()) {
                    Some(api) => api.write_mem_with_width(addr, &data, width),
                    None => Err("J-Link 未连接目标".into()),
                };
                let _ = reply.send(res);
            }
            Ok(Command::SetBreakpoint { addr, reply }) => {
                let device_hint = st.active_params.as_ref().map(|p| p.device.clone());
                let res = match st.api.as_ref().filter(|a| a.is_target_connected()) {
                    Some(api) => {
                        api.freeze_stm32_watchdogs(device_hint.as_deref());
                        match api.set_breakpoint(addr) {
                            Ok(bp) => {
                                st.breakpoints.retain(|x| x.handle != bp.handle);
                                st.breakpoints.push(bp.clone());
                                Ok(bp)
                            }
                            Err(e) => Err(e),
                        }
                    }
                    None => Err("J-Link 未连接目标".into()),
                };
                let _ = reply.send(res);
            }
            Ok(Command::ClearBreakpoint { handle, reply }) => {
                let res = match st.api.as_ref().filter(|a| a.is_target_connected()) {
                    Some(api) => match handle {
                        Some(h) => api.clear_breakpoint(h).map(|()| {
                            let before = st.breakpoints.len();
                            st.breakpoints.retain(|bp| bp.handle != h);
                            before.saturating_sub(st.breakpoints.len())
                        }),
                        None => {
                            let mut cleared = 0usize;
                            for bp in st.breakpoints.drain(..) {
                                if api.clear_breakpoint(bp.handle).is_ok() {
                                    cleared += 1;
                                }
                            }
                            Ok(cleared)
                        }
                    },
                    None => Err("J-Link 未连接目标".into()),
                };
                let _ = reply.send(res);
            }
            Ok(Command::ListBreakpoints { reply }) => {
                let _ = reply.send(st.breakpoints.clone());
            }
            Ok(Command::SetWatchpoint {
                addr,
                access,
                size_bytes,
                reply,
            }) => {
                let device_hint = st.active_params.as_ref().map(|p| p.device.clone());
                let res = match st.api.as_ref().filter(|a| a.is_target_connected()) {
                    Some(api) => {
                        api.freeze_stm32_watchdogs(device_hint.as_deref());
                        let used: Vec<u32> = st.watchpoints.iter().map(|w| w.slot).collect();
                        dwt_set_watchpoint(
                            &mut |a| api.read_mem_u32(a),
                            &mut |a, v| api.write_mem_u32(a, v),
                            &used,
                            addr,
                            &access,
                            size_bytes,
                        )
                        .inspect(|wp| st.watchpoints.push(wp.clone()))
                    }
                    None => Err("J-Link 未连接目标".into()),
                };
                let _ = reply.send(res);
            }
            Ok(Command::ClearWatchpoint { slot, reply }) => {
                let res = match st.api.as_ref().filter(|a| a.is_target_connected()) {
                    Some(api) => match slot {
                        Some(s) => dwt_clear_watchpoint(&mut |a, v| api.write_mem_u32(a, v), s).map(|()| {
                            let before = st.watchpoints.len();
                            st.watchpoints.retain(|w| w.slot != s);
                            before.saturating_sub(st.watchpoints.len())
                        }),
                        None => {
                            let mut cleared = 0usize;
                            for wp in st.watchpoints.drain(..) {
                                if dwt_clear_watchpoint(&mut |a, v| api.write_mem_u32(a, v), wp.slot).is_ok() {
                                    cleared += 1;
                                }
                            }
                            Ok(cleared)
                        }
                    },
                    None => Err("J-Link 未连接目标".into()),
                };
                let _ = reply.send(res);
            }
            Ok(Command::ListWatchpoints { reply }) => {
                let _ = reply.send(st.watchpoints.clone());
            }
            Ok(Command::Step { elf_path, reply }) => {
                let res = match st.api.as_ref().filter(|a| a.is_target_connected()) {
                    Some(api) => api.step_instruction().map(|pc| {
                        let pc_loc = elf_path
                            .as_deref()
                            .filter(|p| p.is_file())
                            .and_then(|p| ElfSymbolizer::load(p).ok())
                            .map(|sym| sym.resolve(pc, false));
                        HaltWaitResult {
                            halted: true,
                            timed_out: false,
                            pc: Some(format!("0x{pc:08X}")),
                            pc_location: pc_loc,
                        }
                    }),
                    None => Err("J-Link 未连接目标".into()),
                };
                let _ = reply.send(res);
            }
            Ok(Command::WaitForHalt {
                timeout_ms,
                elf_path,
                reply,
            }) => {
                if !st.api.as_ref().is_some_and(DllApi::is_target_connected) {
                    let _ = reply.send(Err("J-Link 未连接目标".into()));
                } else {
                    st.pending_halt_waits.push(PendingHaltWait {
                        deadline: Instant::now() + Duration::from_millis(timeout_ms.clamp(20, 120_000)),
                        elf_path,
                        reply,
                    });
                }
            }
            Ok(Command::StartSwo {
                cpu_freq_hz,
                swo_freq_hz,
                port_mask,
                reply,
            }) => {
                let res = match st.api.as_ref().filter(|a| a.is_target_connected()) {
                    Some(api) => {
                        let mask = if port_mask == 0 { 1 } else { port_mask };
                        api.start_swo(cpu_freq_hz, swo_freq_hz, mask).map(|()| {
                            st.swo_active = true;
                            st.swo_port_mask = mask;
                            sync_status(&st);
                            let _ = events.send(JLinkEvent::Sys {
                                text: format!("SWO/ITM 跟踪已开启 (mask=0x{mask:X})"),
                            });
                        })
                    }
                    None => Err("J-Link 未连接目标".into()),
                };
                let _ = reply.send(res);
            }
            Ok(Command::StopSwo { port_mask, reply }) => {
                let res = match st.api.as_ref() {
                    Some(api) => {
                        let r = api.stop_swo(if port_mask == 0 {
                            st.swo_port_mask
                        } else {
                            port_mask
                        });
                        st.swo_active = false;
                        st.swo_port_mask = 0;
                        sync_status(&st);
                        r
                    }
                    None => Ok(()),
                };
                let _ = reply.send(res);
            }
            Ok(Command::SetPower { on, reply }) => {
                let res = match st.api.as_ref() {
                    Some(api) => {
                        st.last_host_reset = Instant::now();
                        api.set_target_power(on)
                    }
                    None => Err("J-Link 尚未初始化，请先连接探针".into()),
                };
                let _ = reply.send(res);
            }
            Ok(Command::SamplePc { elf_path, reply }) => {
                let res = match st.api.as_ref().filter(|a| a.is_target_connected()) {
                    Some(api) => {
                        let was_halted = unsafe { (api.is_halted)() };
                        if was_halted == 0 {
                            unsafe {
                                let _ = (api.halt)();
                            }
                            thread::sleep(Duration::from_millis(2));
                        }
                        let pc_res = api.read_current_pc();
                        if was_halted == 0 {
                            unsafe {
                                (api.go)();
                            }
                        }
                        pc_res.map(|pc| {
                            let sym = elf_path
                                .as_deref()
                                .filter(|p| p.is_file())
                                .and_then(|p| ElfSymbolizer::load(p).ok());
                            Some(match sym {
                                Some(s) => s.resolve(pc, false),
                                None => ResolvedLocation {
                                    address: format!("0x{pc:08X}"),
                                    function: None,
                                    file: None,
                                    line: None,
                                    column: None,
                                },
                            })
                        })
                    }
                    None => Ok(None),
                };
                let _ = reply.send(res);
            }
            Ok(Command::Flash { params, reply }) => {
                let started = Instant::now();
                let res = (|| -> Result<FlashResult, String> {
                    if st.api.is_none() || params.connect.jlink_dir.is_some() {
                        if let Some(old) = st.api.take() {
                            old.close_safely();
                        }
                        st.api = Some(DllApi::load(params.connect.jlink_dir.as_deref())?);
                    }
                    let api = st.api.as_ref().unwrap();
                    let reconnect_reason = if !api.is_target_connected() {
                        Some(String::new())
                    } else {
                        match st.active_params.as_ref() {
                            None => Some(String::new()),
                            Some(p) => connection_mismatch(
                                &JLinkConnectParams {
                                    serial_number: st.serial,
                                    ..p.clone()
                                },
                                &params.connect,
                            ),
                        }
                    };
                    if let Some(reason) = reconnect_reason {
                        if !reason.is_empty() {
                            let _ = events.send(JLinkEvent::Sys {
                                text: format!("烧录目标与当前连接不同，正在切换：{reason}"),
                            });
                        }
                        progress::update("连接探针", None);
                        let sn = api.open_and_connect(&params.connect)?;
                        st.serial = Some(sn);
                        st.active_params = Some(params.connect.clone());
                        st.breakpoints.clear();
                        st.watchpoints.clear();
                        st.last_flash = None;
                        st.cortex_m = None;
                    }
                    let segments = firmware::load_segments(&params.firmware_path, params.base_addr)?;

                    // Stop RTT before erasing/flashing, resolve _SEGGER_RTT address from ELF/MAP.
                    unsafe {
                        let _ = (api.rtt_control)(RTT_CMD_STOP, std::ptr::null_mut());
                    }
                    st.rtt_active = false;

                    let mut target = ProtectionTarget {
                        api,
                        connect: JLinkConnectParams {
                            serial_number: st.serial,
                            ..params.connect.clone()
                        },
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
                    if prepared.unlocked {
                        st.breakpoints.clear();
                        st.watchpoints.clear();
                        st.last_flash = None;
                        st.last_host_reset = Instant::now();
                    }

                    let resolved_rtt = params.explicit_rtt_addr.or_else(|| {
                        resolve_rtt_address(params.elf_path.as_deref(), params.map_path.as_deref())
                    });
                    if let Some(p) = st.active_params.as_mut() {
                        p.rtt_address = resolved_rtt;
                    }

                    let sha = compute_file_sha256(&params.firmware_path).ok();
                    let identity = FlashIdentity::new(&params, sha.as_ref());
                    progress::update("校验芯片内容", None);
                    // 回读必须取自芯片本身，不能命中 DLL 的 Flash 缓存。
                    let _ = api.exec_cmd("SetAllowFlashCache = 0");
                    let skipped_identical = can_skip_flash(
                        params.force,
                        st.last_flash.as_ref(),
                        identity.as_ref(),
                        &segments,
                        |addr, len| api.read_mem_with_width(addr, len, 0),
                    );
                    let bytes_written = if skipped_identical {
                        0
                    } else {
                        // 先作废记录：擦写中途失败时，芯片内容已不是上次那份固件。
                        st.last_flash = None;
                        progress::update("擦写 Flash", None);
                        if let Some(set_cb) = api.set_flash_progress {
                            unsafe { set_cb(Some(on_flash_progress)) };
                        }
                        let flashed = api.flash_file(&params.firmware_path, params.base_addr);
                        if let Some(set_cb) = api.set_flash_progress {
                            unsafe { set_cb(None) };
                        }
                        flashed?;
                        st.last_flash = identity;
                        firmware::total_bytes(&segments) as i32
                    };
                    if params.lock_after {
                        let locked = protection::lock_after_flash(&prepared, &segments, &mut target);
                        let _ = api.exec_cmd("SetAllowFlashCache = 1");
                        st.last_host_reset = Instant::now();
                        let report = locked?;
                        // 调试器保持连接时受保护的芯片无法运行，必须释放。
                        disconnect_inner(&mut st);
                        st.last_error = None;
                        sync_status(&st);
                        let _ = events.send(JLinkEvent::Epoch {
                            text: format!("=== FLASHED & READ-PROTECTED ({}) ===", params.connect.device),
                        });
                        return Ok(FlashResult {
                            firmware_path: params.firmware_path.display().to_string(),
                            elf_path: params.elf_path.map(|p| p.display().to_string()),
                            rtt_address: resolved_rtt.map(|a| format!("0x{a:08X}")),
                            bytes_written,
                            skipped_identical,
                            sha256: sha,
                            rtt_attached: false,
                            up_channels: Vec::new(),
                            down_channels: Vec::new(),
                            duration_ms: started.elapsed().as_millis() as u64,
                            protection: Some(report),
                        });
                    }
                    let _ = api.exec_cmd("SetAllowFlashCache = 1");

                    // Reset (halted at vector), clear stale pre-reset RTT magic so Bootloader->APP
                    // re-initializes it cleanly before attach, reset-go, then attach RTT.
                    progress::update("复位运行", None);
                    unsafe {
                        (api.set_reset_delay)(10);
                        let rc = (api.reset)();
                        if rc < 0 {
                            return Err(format!("烧录后复位失败 (code {rc})"));
                        }
                    }
                    st.last_host_reset = Instant::now();
                    let _ = events.send(JLinkEvent::Epoch {
                        text: if skipped_identical {
                            format!(
                                "=== FLASH SKIPPED (IDENTICAL, VERIFIED BY READBACK) · RESET {} ===",
                                params.connect.device
                            )
                        } else {
                            format!(
                                "=== FLASHED {} ({}) ===",
                                params
                                    .firmware_path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("firmware"),
                                params.connect.device
                            )
                        },
                    });
                    api.clear_rtt_magic_if_present(resolved_rtt);
                    unsafe {
                        (api.go)();
                    }
                    st.consecutive_errors = 0;
                    st.rtt_scan_attempts = 0;

                    api.wait_rtt_magic_ready(resolved_rtt, Duration::from_millis(1600));
                    let mut rtt_attached = false;
                    match api.start_rtt(resolved_rtt) {
                        Ok((up, down)) => {
                            st.rtt_active = true;
                            st.up_channels = up.clone();
                            st.down_channels = down.clone();
                            st.last_error = None;
                            rtt_attached = true;
                            let _ = events.send(JLinkEvent::ChannelsChanged {
                                up: st.up_channels.clone(),
                                down: st.down_channels.clone(),
                            });
                            warn_blocking_channels(&up, &events);
                            warn_blocking_channels(&down, &events);
                        }
                        Err(err) => {
                            st.rtt_active = false;
                            st.last_error = Some(err.clone());
                            let _ = events.send(JLinkEvent::Sys {
                                text: format!("烧录成功，但 RTT 未就绪：{err}"),
                            });
                        }
                    }

                    sync_status(&st);
                    Ok(FlashResult {
                        firmware_path: params.firmware_path.display().to_string(),
                        elf_path: params.elf_path.map(|p| p.display().to_string()),
                        rtt_address: resolved_rtt.map(|a| format!("0x{a:08X}")),
                        bytes_written,
                        skipped_identical,
                        sha256: sha,
                        rtt_attached,
                        up_channels: st.up_channels.clone(),
                        down_channels: st.down_channels.clone(),
                        duration_ms: started.elapsed().as_millis() as u64,
                        protection: protection::unlocked_report(&prepared),
                    })
                })();
                if let Err(ref e) = res {
                    st.last_error = Some(e.clone());
                    sync_status(&st);
                }
                let _ = reply.send(res);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                disconnect_inner(&mut st);
                break;
            }
        }

        // 芯片自行复位（看门狗、软件复位、掉电）不会经过上位机，只能靠内核标志发现。
        if st.last_core_poll.elapsed() >= Duration::from_millis(500) {
            st.last_core_poll = Instant::now();
            if let Some(api) = st.api.as_ref().filter(|a| a.is_target_connected()) {
                if *st.cortex_m.get_or_insert_with(|| api.is_cortex_m()) {
                    let flagged = api
                        .read_mem_u32(DHCSR)
                        .is_ok_and(|v| v & DHCSR_S_RESET_ST != 0);
                    if flagged && st.last_host_reset.elapsed() > HOST_RESET_GRACE {
                        let _ = events.send(JLinkEvent::CoreReset);
                    }
                }
            }
        }

        // Drain SWO/ITM stimulus ports if enabled.
        if st.swo_active {
            if let Some(api) = st.api.as_ref() {
                for port in 0..32u32 {
                    if (st.swo_port_mask & (1 << port)) != 0 {
                        if let Ok(bytes) = api.drain_swo_port(port) {
                            if !bytes.is_empty() {
                                let _ = events.send(JLinkEvent::Log {
                                    source: "SWO".into(),
                                    channel: Some(port),
                                    channel_name: Some(format!("ITM#{port}")),
                                    bytes,
                                });
                            }
                        }
                    }
                }
            }
        }

        // Resolve any pending non-blocking wait_for_halt requests.
        if !st.pending_halt_waits.is_empty() {
            let now = Instant::now();
            if let Some(api) = st.api.as_ref() {
                let halted_rc = unsafe { (api.is_halted)() };
                if halted_rc > 0 {
                    let pc = api.read_current_pc().ok();
                    for w in st.pending_halt_waits.drain(..) {
                        let sym = w
                            .elf_path
                            .as_deref()
                            .filter(|p| p.is_file())
                            .and_then(|p| ElfSymbolizer::load(p).ok());
                        let pc_loc = pc.map(|addr| match sym.as_ref() {
                            Some(s) => s.resolve(addr, false),
                            None => ResolvedLocation {
                                address: format!("0x{addr:08X}"),
                                function: None,
                                file: None,
                                line: None,
                                column: None,
                            },
                        });
                        let _ = w.reply.send(Ok(HaltWaitResult {
                            halted: true,
                            timed_out: false,
                            pc: pc.map(|a| format!("0x{a:08X}")),
                            pc_location: pc_loc,
                        }));
                    }
                } else {
                    let mut still_waiting = Vec::with_capacity(st.pending_halt_waits.len());
                    for w in st.pending_halt_waits.drain(..) {
                        if now >= w.deadline {
                            let _ = w.reply.send(Ok(HaltWaitResult {
                                halted: false,
                                timed_out: true,
                                pc: None,
                                pc_location: None,
                            }));
                        } else {
                            still_waiting.push(w);
                        }
                    }
                    st.pending_halt_waits = still_waiting;
                }
            }
        }

        // Drain all active RTT Up channels cleanly without stopping on partial reads.
        if st.rtt_active {
            let mut failed = false;
            let channels = st.up_channels.clone();
            if let Some(api) = st.api.as_ref() {
                for ch in &channels {
                    match api.drain_rtt_channel(ch.index) {
                        Ok(bytes) if !bytes.is_empty() => {
                            st.consecutive_errors = 0;
                            let _ = events.send(JLinkEvent::Log {
                                source: "RTT".into(),
                                channel: Some(ch.index),
                                channel_name: Some(ch.name.clone()),
                                bytes,
                            });
                        }
                        Ok(_) => {}
                        Err(_) => {
                            st.consecutive_errors += 1;
                            if st.consecutive_errors >= 5 {
                                failed = true;
                            }
                            break;
                        }
                    }
                }
            }
            if failed {
                st.rtt_active = false;
                st.last_error = Some("RTT 连接中断，正在等待重连…".into());
                sync_status(&st);
                let _ = events.send(JLinkEvent::Sys {
                    text: "RTT 读取连续异常，将尝试自动重连…".into(),
                });
            }
        } else if let Some(params) = st.active_params.clone() {
            if st.last_reconnect.elapsed() >= Duration::from_secs(3) {
                st.last_reconnect = Instant::now();
                let connected = st.api.as_ref().is_some_and(DllApi::is_target_connected);
                if !connected {
                    let _ = connect_inner(&mut st, &params);
                } else if st.rtt_scan_attempts < 5 {
                    if let Some(api) = st.api.as_ref() {
                        match api.start_rtt(params.rtt_address) {
                            Ok((up, down)) => {
                                st.rtt_active = true;
                                st.rtt_scan_attempts = 0;
                                st.consecutive_errors = 0;
                                st.up_channels = up.clone();
                                st.down_channels = down.clone();
                                st.last_error = None;
                                sync_status(&st);
                                let _ = events.send(JLinkEvent::ChannelsChanged {
                                    up: st.up_channels.clone(),
                                    down: st.down_channels.clone(),
                                });
                                let _ = events.send(JLinkEvent::Sys {
                                    text: "RTT 已恢复连接".into(),
                                });
                                warn_blocking_channels(&up, &events);
                                warn_blocking_channels(&down, &events);
                            }
                            Err(_) => {
                                st.rtt_scan_attempts += 1;
                                if st.rtt_scan_attempts == 5 {
                                    let _ = events.send(JLinkEvent::Sys {
                                        text: "已连续 5 次未扫描到 _SEGGER_RTT 控制块，暂停自动重扫（可在重置/烧录/重连或指定 ELF 后恢复）".into(),
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_jlink_device_suffix_fallbacks() {
        let c1 = device_name_candidates("STM32F407ZGT6");
        assert_eq!(c1, vec!["STM32F407ZGT6", "STM32F407ZG"]);
        let c2 = device_name_candidates("stm32f030c8tx");
        assert!(c2.iter().any(|s| s == "STM32F030C8"));
    }

    #[test]
    fn decodes_rtt_flags_and_reset_modes() {
        assert_eq!(decode_rtt_mode(0), "NO_BLOCK_SKIP");
        assert_eq!(decode_rtt_mode(1), "NO_BLOCK_TRIM");
        assert_eq!(decode_rtt_mode(2), "BLOCK_IF_FIFO_FULL");
        assert_eq!(decode_rtt_mode(0x102), "BLOCK_IF_FIFO_FULL");
        assert_eq!(normalize_reset_mode(None).unwrap(), "normal");
        assert_eq!(normalize_reset_mode(Some("CORE")).unwrap(), "core");
        assert_eq!(normalize_reset_mode(Some("pin")).unwrap(), "pin");
        assert!(normalize_reset_mode(Some("invalid")).is_err());
    }

    #[test]
    fn encodes_dwt_watchpoint_v7m_and_v8m_with_alignment_checks() {
        assert_eq!(
            encode_dwt_watchpoint(0x2000_0100, "write", 4, false).unwrap(),
            (2, 0x0806, "write")
        );
        assert_eq!(
            encode_dwt_watchpoint(0x2000_0102, "rw", 2, true).unwrap(),
            (1, 0x0414, "rw")
        );
        assert_eq!(
            encode_dwt_watchpoint(0x2000_0100, "read", 4, true).unwrap(),
            (2, 0x0816, "read")
        );
        assert!(encode_dwt_watchpoint(0x2000_0102, "write", 4, true).is_err());
        assert!(encode_dwt_watchpoint(0x2000_0100, "exec", 4, false).is_err());
    }

    #[test]
    fn recognizes_stm32f2_f4_f7_for_dbgmcu_watchdog_freeze() {
        assert!(DllApi::is_stm32f2_f4_f7("STM32F407ZGT6"));
        assert!(DllApi::is_stm32f2_f4_f7("stm32f429zi"));
        assert!(DllApi::is_stm32f2_f4_f7("STM32F746NG"));
        assert!(!DllApi::is_stm32f2_f4_f7("STM32F103C8"));
        assert!(!DllApi::is_stm32f2_f4_f7("STM32H743VI"));
    }

    fn connect_params(serial: Option<u32>, device: &str) -> JLinkConnectParams {
        JLinkConnectParams {
            jlink_dir: None,
            serial_number: serial,
            device: device.into(),
            interface: "SWD".into(),
            speed_khz: 4000,
            rtt_address: None,
        }
    }

    #[test]
    fn flash_request_for_another_probe_or_chip_forces_reconnect() {
        let active = connect_params(Some(111), "STM32F407ZG");
        assert!(connection_mismatch(&active, &connect_params(Some(111), "stm32f407zg")).is_none());
        assert!(connection_mismatch(&active, &connect_params(None, "STM32F407ZG")).is_none());
        let other_board = connection_mismatch(&active, &connect_params(Some(222), "STM32F407ZG"));
        assert!(other_board.unwrap().contains("222"));
        assert!(connection_mismatch(&active, &connect_params(Some(111), "STM32F103C8")).is_some());
        let jtag = JLinkConnectParams {
            interface: "JTAG".into(),
            ..connect_params(Some(111), "STM32F407ZG")
        };
        assert!(connection_mismatch(&active, &jtag).is_some());
    }

    #[test]
    fn identical_flash_is_skipped_only_after_readback_matches() {
        let segs = [firmware::Segment {
            addr: 0x0800_0000,
            data: vec![0xA5; 64],
        }];
        let params = |file: &str, base: u32| FlashParams {
            firmware_path: file.into(),
            base_addr: base,
            elf_path: None,
            map_path: None,
            explicit_rtt_addr: None,
            force: false,
            unlock_protection: false,
            lock_after: false,
            connect: connect_params(None, "STM32F407ZG"),
        };
        let sha = "abc".to_owned();
        let id = FlashIdentity::new(&params("a.bin", 0x0800_0000), Some(&sha));
        let same = |_: u32, n: usize| Ok(vec![0xA5; n]);
        assert!(can_skip_flash(false, id.as_ref(), id.as_ref(), &segs, same));
        // 换过板子或被其他工具烧过：记录相同但芯片内容不同。
        assert!(!can_skip_flash(false, id.as_ref(), id.as_ref(), &segs, |_, n| Ok(vec![0xFF; n])));
        // 上次烧录失败后记录已清空。
        assert!(!can_skip_flash(false, None, id.as_ref(), &segs, same));
        assert!(!can_skip_flash(true, id.as_ref(), id.as_ref(), &segs, same));
        // 同一 .bin 换了基址不是同一份烧录内容；.hex 自带地址，不受基址影响。
        assert_ne!(id, FlashIdentity::new(&params("a.bin", 0x0801_0000), Some(&sha)));
        assert_eq!(
            FlashIdentity::new(&params("a.hex", 0), Some(&sha)),
            FlashIdentity::new(&params("a.hex", 4), Some(&sha))
        );
    }

    #[test]
    fn sets_watchpoint_on_free_comparator_of_simulated_v8m_core() {
        let mem = std::cell::RefCell::new(BTreeMap::from([
            (0xE000_ED00u32, 0x410F_D213u32), // Cortex-M33
            (0xE000_1000, 4 << 28),
        ]));
        let mut rd = |a: u32| Ok(*mem.borrow().get(&a).unwrap_or(&0));
        let mut wr = |a: u32, v: u32| {
            mem.borrow_mut().insert(a, v);
            Ok(())
        };
        let wp = dwt_set_watchpoint(&mut rd, &mut wr, &[0], 0x2000_0010, "read", 4).unwrap();
        assert_eq!(wp.slot, 1);
        assert_eq!(mem.borrow()[&0xE000_1030], 0x2000_0010);
        assert_eq!(mem.borrow()[&0xE000_1038], 0x0816);
        assert_ne!(mem.borrow()[&0xE000_EDFC] & (1 << 24), 0);
        assert!(!is_cortex_m_cpuid(0) && !is_cortex_m_cpuid(0xFFFF_FFFF));
    }

    #[test]
    fn analyzes_simulated_hardfault_frame() {
        let frame_sp = 0x2000_1000u32;
        let mut frame = [0u32; 8];
        frame[5] = 0x0800_0101; // LR
        frame[6] = 0x0800_0042; // PC
        let by_upper = BTreeMap::from([
            ("PC".to_owned(), 0x0800_0200u32),
            ("LR".to_owned(), 0xFFFF_FFF9),
            ("MSP".to_owned(), frame_sp),
            ("PSP".to_owned(), 0),
            ("XPSR".to_owned(), 3),
        ]);
        let sample = |auto_halted| CoreSample {
            registers: BTreeMap::new(),
            by_upper: by_upper.clone(),
            symbolizer: None,
            device_hint: None,
            was_halted: false,
            auto_halted,
        };
        let mut read = |addr: u32, len: usize, _w: u32| -> Result<Vec<u8>, String> {
            match addr {
                0xE000_ED00 => Ok(0x410F_C241u32.to_le_bytes().to_vec()),
                0xE000_ED04 => Ok(3u32.to_le_bytes().to_vec()),
                0xE000_ED28 => Ok((1u32 << 25).to_le_bytes().to_vec()),
                0xE000_ED2C => Ok((1u32 << 30).to_le_bytes().to_vec()),
                a if a == frame_sp => Ok(frame.iter().flat_map(|w| w.to_le_bytes()).collect()),
                _ => Ok(vec![0; len]),
            }
        };
        let d = analyze_cortex_m(sample(true), &mut read);
        assert_eq!(d.active_exception.as_deref(), Some("HardFault"));
        assert!(d.kept_halted_on_fault && d.halted);
        assert!(d.fault_hints.iter().any(|h| h.contains("DIVBYZERO")));
        assert_eq!(d.exception_frame.unwrap()["PC"], "0x08000042");
        assert!(!analyze_cortex_m(sample(false), &mut read).kept_halted_on_fault);
    }
}
