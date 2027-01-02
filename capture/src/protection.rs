//! STM32 / GD32 读保护：烧录前解除、烧录后加锁，J-Link 与 probe-rs 后端共用。
//!
//! 寄存器布局与解锁序列对照 ST CMSIS 头文件、兆易官方固件库、SEGGER 官方 *_Lock.jlink
//! 与 OpenOCD 核对。GD32 的“低级别保护”在这里等同 Level 1，“高级别保护”等同 Level 2。
//! 只会写入 Level 0 / Level 1；Level 2 永久且不可逆，这里不提供任何写入途径。

use crate::firmware::{self, Segment};
use crate::progress;
use serde::Serialize;
use std::thread;
use std::time::{Duration, Instant};

/// 2MB 双 Bank 芯片解除保护时的全片擦除可能超过 30 秒。
const ERASE_TIMEOUT: Duration = Duration::from_secs(90);
const SUPPORTED: &str = "STM32 F0 / F1 / F2 / F3 / F4 / F7 / G0 / G4 / C0 / L0 / L1 / L4 / L5 / U0 / U3 / U5 / H7 / WL；GD32 F10x / F1x0 / F20x / F30x / F3x0 / F403 / F4xx / E10x / E23x / E50x / C10x / L233";
pub const POWER_CYCLE_NOTE: &str =
    "已加读保护 (RDP Level 1) 并断开调试器。请给目标重新上电后再运行：调试器接入期间，受保护的芯片不能从 Flash 执行，RTT 与 Fault 诊断也不可用";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Level0,
    Level1,
    Level2,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProtectionReport {
    /// 烧录前解除了读保护（芯片已全片擦除）。
    pub unlocked: bool,
    /// 烧录后已加读保护。
    pub locked: bool,
    pub power_cycle_required: bool,
    pub note: Option<String>,
}

/// 调试后端需要提供的最小能力。
pub trait Target {
    fn read32(&mut self, addr: u32) -> Result<u32, String>;
    fn write32(&mut self, addr: u32, value: u32) -> Result<(), String>;
    fn write16(&mut self, addr: u32, value: u16) -> Result<(), String>;
    /// 绕过任何缓存，从芯片读取。
    fn read_flash(&mut self, addr: u32, len: usize) -> Result<Vec<u8>, String>;
    fn reset_halt(&mut self) -> Result<(), String>;
    /// 选项字节重载会复位芯片并可能断开调试连接，因此需要完整重连。
    fn reopen(&mut self) -> Result<(), String>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    /// F0 / F1 / F3 与多数 GD32：选项字节需整体擦除后重写。
    Bytes(OptionBytes),
    /// F2 / F4 / F7：FLASH_OPTCR。
    Optcr,
    /// G0 / G4 / C0 / L4 / U0 / WL：FLASH_OPTR；带 TrustZone 的 L5 / U3 / U5 寄存器偏移不同。
    Optr { busy: u32, trustzone: bool },
    /// L0 / L1：带反码的选项字。
    Pecr,
    /// H7：FLASH_OPTSR_PRG。
    H7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OptionBytes {
    /// 状态寄存器布局：true 为 F1 式（保护状态 1 位，其余选项从第 2 位起），
    /// false 为 F0 式（保护状态 2 位，其余选项从第 8 位起）。
    f1: bool,
    /// 只接受 32 位编程的控制器，反码由软件给出。
    word: bool,
    /// 选项字节个数（不含反码）。
    count: usize,
    open: u8,
    closed: u8,
}

const ST_F1: OptionBytes = OptionBytes { f1: true, word: false, count: 8, open: 0xA5, closed: 0x00 };
const ST_F0: OptionBytes = OptionBytes { f1: false, word: false, count: 8, open: 0xAA, closed: 0xBB };
const GD_F10: OptionBytes = OptionBytes { f1: true, word: false, count: 8, open: 0xA5, closed: 0xBB };
const GD_E10: OptionBytes = OptionBytes { word: true, ..GD_F10 };
const GD_F1X0: OptionBytes = OptionBytes { f1: false, count: 6, ..GD_F10 };
const GD_E23: OptionBytes = OptionBytes { word: true, ..GD_F1X0 };

const M3: u32 = 0xC23;
const M4: u32 = 0xC24;
const M23: u32 = 0xD20;
const M33: u32 = 0xD21;

#[derive(Debug, PartialEq, Eq)]
struct Family {
    prefix: &'static str,
    layout: Layout,
    flash: u32,
    idcode: u32,
    /// 调试暂停期间冻结看门狗，避免擦写选项字节中途被复位：(寄存器, 位)。
    freeze: (u32, u32),
    /// 空表示不按 DEV_ID 判断：GD32 沿用了 STM32 的编号，手册也未逐型号列出。
    dev_ids: &'static [u32],
    /// 内核 PARTNO，用来区分 DEV_ID 相同的 STM32F1 与各 GD32 系列；None 表示 DEV_ID 已足够。
    core: Option<u32>,
}

const fn gd32(prefix: &'static str, layout: Layout, dbg: u32, core: u32) -> Family {
    Family {
        prefix,
        layout,
        flash: 0x4002_2000,
        idcode: dbg,
        freeze: (dbg + 4, (1 << 8) | (1 << 9)),
        dev_ids: &[],
        core: Some(core),
    }
}

const fn gd32f4(prefix: &'static str) -> Family {
    Family {
        flash: 0x4002_3C00,
        freeze: (0xE004_2008, FZ_BITS),
        ..gd32(prefix, Layout::Optcr, 0xE004_2000, M4)
    }
}

const FZ_BITS: u32 = (1 << 11) | (1 << 12);

const FAMILIES: &[Family] = &[
    Family {
        prefix: "STM32F0",
        layout: Layout::Bytes(ST_F0),
        flash: 0x4002_2000,
        idcode: 0x4001_5800,
        freeze: (0x4001_5808, FZ_BITS),
        dev_ids: &[0x440, 0x442, 0x444, 0x445, 0x448],
        core: None,
    },
    Family {
        prefix: "STM32F1",
        layout: Layout::Bytes(ST_F1),
        flash: 0x4002_2000,
        idcode: 0xE004_2000,
        freeze: (0xE004_2004, (1 << 8) | (1 << 9)),
        dev_ids: &[0x410, 0x412, 0x414, 0x418, 0x420, 0x428, 0x430],
        core: Some(M3),
    },
    Family {
        prefix: "STM32F3",
        layout: Layout::Bytes(ST_F0),
        flash: 0x4002_2000,
        idcode: 0xE004_2000,
        freeze: (0xE004_2008, FZ_BITS),
        dev_ids: &[0x422, 0x432, 0x438, 0x439, 0x446],
        core: None,
    },
    Family {
        prefix: "STM32F2",
        layout: Layout::Optcr,
        flash: 0x4002_3C00,
        idcode: 0xE004_2000,
        freeze: (0xE004_2008, FZ_BITS),
        dev_ids: &[0x411],
        core: None,
    },
    Family {
        prefix: "STM32F4",
        layout: Layout::Optcr,
        flash: 0x4002_3C00,
        idcode: 0xE004_2000,
        freeze: (0xE004_2008, FZ_BITS),
        // 0x411：F405/407 A 版芯片的勘误，读出的是 F2 的 ID，两者布局相同。
        dev_ids: &[
            0x411, 0x413, 0x419, 0x421, 0x423, 0x431, 0x433, 0x434, 0x441, 0x458, 0x463,
        ],
        core: None,
    },
    Family {
        prefix: "STM32F7",
        layout: Layout::Optcr,
        flash: 0x4002_3C00,
        idcode: 0xE004_2000,
        freeze: (0xE004_2008, FZ_BITS),
        dev_ids: &[0x449, 0x451, 0x452],
        core: None,
    },
    Family {
        prefix: "STM32G0",
        layout: Layout::Optr { busy: 0x7 << 16, trustzone: false },
        flash: 0x4002_2000,
        idcode: 0x4001_5800,
        freeze: (0x4001_5808, FZ_BITS),
        dev_ids: &[0x456, 0x460, 0x466, 0x467],
        core: None,
    },
    Family {
        prefix: "STM32C0",
        layout: Layout::Optr { busy: 0x5 << 16, trustzone: false },
        flash: 0x4002_2000,
        idcode: 0x4001_5800,
        freeze: (0x4001_5808, FZ_BITS),
        dev_ids: &[0x443, 0x44C, 0x44D, 0x453, 0x493],
        core: None,
    },
    Family {
        prefix: "STM32G4",
        layout: Layout::Optr { busy: 1 << 16, trustzone: false },
        flash: 0x4002_2000,
        idcode: 0xE004_2000,
        freeze: (0xE004_2008, FZ_BITS),
        dev_ids: &[0x468, 0x469, 0x479],
        core: None,
    },
    Family {
        prefix: "STM32L4",
        layout: Layout::Optr { busy: 1 << 16, trustzone: false },
        flash: 0x4002_2000,
        idcode: 0xE004_2000,
        freeze: (0xE004_2008, FZ_BITS),
        dev_ids: &[0x415, 0x435, 0x461, 0x462, 0x464, 0x470, 0x471],
        core: None,
    },
    Family {
        prefix: "STM32L0",
        layout: Layout::Pecr,
        flash: 0x4002_2000,
        idcode: 0x4001_5800,
        freeze: (0x4001_5808, FZ_BITS),
        dev_ids: &[0x417, 0x425, 0x447, 0x457],
        core: None,
    },
    Family {
        prefix: "STM32L1",
        layout: Layout::Pecr,
        flash: 0x4002_3C00,
        idcode: 0xE004_2000,
        freeze: (0xE004_2008, FZ_BITS),
        dev_ids: &[0x416, 0x427, 0x429, 0x436, 0x437],
        core: None,
    },
    Family {
        prefix: "STM32H7",
        layout: Layout::H7,
        flash: 0x5200_2000,
        idcode: 0x5C00_1000,
        freeze: (0x5C00_1054, 1 << 18),
        dev_ids: &[0x450, 0x480, 0x483],
        core: None,
    },
    Family {
        prefix: "STM32L5",
        layout: Layout::Optr { busy: 1 << 16, trustzone: true },
        flash: 0x4002_2000,
        idcode: 0xE004_4000,
        freeze: (0xE004_4008, FZ_BITS),
        dev_ids: &[0x472],
        core: None,
    },
    Family {
        prefix: "STM32U5",
        layout: Layout::Optr { busy: 0x3 << 16, trustzone: true },
        flash: 0x4002_2000,
        idcode: 0xE004_4000,
        freeze: (0xE004_4008, FZ_BITS),
        dev_ids: &[0x455, 0x476, 0x481, 0x482],
        core: None,
    },
    Family {
        prefix: "STM32U3",
        layout: Layout::Optr { busy: 0x3 << 16, trustzone: true },
        flash: 0x4002_2000,
        idcode: 0xE004_4000,
        freeze: (0xE004_4008, FZ_BITS),
        dev_ids: &[0x42A, 0x454],
        core: None,
    },
    Family {
        prefix: "STM32U0",
        layout: Layout::Optr { busy: 0x5 << 16, trustzone: false },
        flash: 0x4002_2000,
        idcode: 0x4001_5800,
        freeze: (0x4001_5808, FZ_BITS),
        dev_ids: &[0x459, 0x489],
        core: None,
    },
    Family {
        prefix: "STM32WL",
        layout: Layout::Optr { busy: 0x5 << 16, trustzone: false },
        flash: 0x5800_4000,
        idcode: 0xE004_2000,
        freeze: (0xE004_203C, FZ_BITS),
        dev_ids: &[0x497],
        core: None,
    },
    gd32("GD32F10", Layout::Bytes(GD_F10), 0xE004_2000, M3),
    gd32("GD32F20", Layout::Bytes(GD_F10), 0xE004_2000, M3),
    gd32("GD32F30", Layout::Bytes(GD_F10), 0xE004_2000, M4),
    gd32("GD32F403", Layout::Bytes(GD_F10), 0xE004_2000, M4),
    gd32("GD32F13", Layout::Bytes(GD_F1X0), 0xE004_2000, M3),
    gd32("GD32F15", Layout::Bytes(GD_F1X0), 0xE004_2000, M3),
    gd32("GD32F17", Layout::Bytes(GD_F1X0), 0xE004_2000, M3),
    gd32("GD32F19", Layout::Bytes(GD_F1X0), 0xE004_2000, M3),
    gd32("GD32F31", Layout::Bytes(GD_F1X0), 0xE004_2000, M4),
    gd32("GD32F33", Layout::Bytes(GD_F1X0), 0xE004_2000, M4),
    gd32("GD32F35", Layout::Bytes(GD_F1X0), 0xE004_2000, M4),
    gd32("GD32E10", Layout::Bytes(GD_E10), 0xE004_2000, M4),
    gd32("GD32C10", Layout::Bytes(GD_E10), 0xE004_2000, M4),
    gd32("GD32E50", Layout::Bytes(GD_E10), 0xE004_4000, M33),
    gd32("GD32L233", Layout::Bytes(GD_E10), 0x4001_5800, M23),
    gd32("GD32E23", Layout::Bytes(GD_E23), 0x4001_5800, M23),
    gd32f4("GD32F405"),
    gd32f4("GD32F407"),
    gd32f4("GD32F425"),
    gd32f4("GD32F427"),
    gd32f4("GD32F450"),
    gd32f4("GD32F470"),
];

const KEY1: u32 = 0x4567_0123;
const KEY2: u32 = 0xCDEF_89AB;
const OPTKEY1: u32 = 0x0819_2A3B;
const OPTKEY2: u32 = 0x4C5D_6E7F;
const PEKEY: (u32, u32) = (0x89AB_CDEF, 0x0203_0405);
const PE_OPTKEY: (u32, u32) = (0xFBEA_D9C8, 0x2425_2627);
const OB_BASE: u32 = 0x1FFF_F800;
const CPUID: u32 = 0xE000_ED00;
const PECR_OB: u32 = 0x1FF8_0000;

/// 除 F1 外，Level 1 统一写 0xBB：与 Level 2 的 0xCC 相差 6 个位，误码也不会落到永久锁死。
const RDP_L1: u32 = 0xBB;
const RDP_L0: u32 = 0xAA;

/// 不支持的系列及原因；型号前缀会与已支持的系列重叠，须先于 FAMILIES 判断。
const UNSUPPORTED: &[(&[&str], &str)] = &[
    (
        &["STM32H5", "STM32H7R", "STM32H7S"],
        "该系列没有 RDP，改用产品生命周期状态；回退需要预先写入的调试认证密码或证书，操作不当会永久锁死芯片",
    ),
    (
        &["STM32WB0", "STM32WL3", "STM32WBA"],
        "该系列的 Flash 控制器或加锁流程与其他 STM32 不同，尚未适配",
    ),
    (
        &["STM32WB"],
        "该系列的 Flash 中带有 ST 无线固件 (FUS/协议栈)，解除保护后可能无法恢复，请用 STM32CubeProgrammer 操作",
    ),
    (&["STM32N6"], "该系列没有片内 Flash"),
    (
        &["GD32VF", "GD32VW", "GD32W51", "GD32A", "GD32H7", "GD32F5", "GD32G5"],
        "该系列的内核或选项字节控制器与其他 GD32 不同，尚未适配",
    ),
];

/// 与 STM32F103 中容量共用 DEV_ID 0x410 的 GD32，可由版本号认出。
fn gd32_by_revision(raw: u32) -> Option<(&'static str, &'static [&'static str])> {
    if raw & 0xFFF != 0x410 {
        return None;
    }
    match raw >> 16 {
        0x1303 => Some(("GD32F1x0", &["GD32F13", "GD32F15", "GD32F17", "GD32F19"])),
        0x1704 => Some(("GD32F3x0", &["GD32F31", "GD32F33", "GD32F35"])),
        0x1906 => Some(("GD32VF103", &[])),
        0x1909 => Some(("GD32E23x", &["GD32E23"])),
        _ => None,
    }
}

/// 该型号能否自动加锁、解锁；不能时返回原因。
pub fn check_supported(device: &str) -> Result<(), String> {
    family(device).map(|_| ())
}

fn decode_rdp(byte: u32) -> Level {
    match byte & 0xFF {
        0xAA => Level::Level0,
        0xCC => Level::Level2,
        _ => Level::Level1,
    }
}

/// 已核对过芯片 ID 的目标；只有拿到它才允许写选项字节。
#[derive(Clone, Copy, Debug)]
pub struct Chip(&'static Family);

fn family(device: &str) -> Result<&'static Family, String> {
    let name = device.trim().to_ascii_uppercase();
    if let Some((_, why)) =
        UNSUPPORTED.iter().find(|(names, _)| names.iter().any(|n| name.starts_with(n)))
    {
        return Err(format!("{device} 暂不支持自动读保护：{why}"));
    }
    FAMILIES
        .iter()
        .find(|f| name.starts_with(f.prefix))
        .ok_or_else(|| format!("{device} 暂不支持自动读保护（目前支持 {SUPPORTED}）"))
}

fn identify(device: &str, t: &mut dyn Target) -> Result<Chip, String> {
    let fam = family(device)?;
    let raw = t.read32(fam.idcode)?;
    // 选项位偏移不同的芯片照写会误开硬件看门狗，因此认出别的系列就停。
    if let Some((actual, prefixes)) = gd32_by_revision(raw) {
        if !prefixes.contains(&fam.prefix) {
            return Err(format!(
                "检测到兆易 {actual} 芯片，与所选型号 {device} 的选项字节布局不同，已停止读保护操作，请改选对应的 GD32 型号"
            ));
        }
    }
    let dev = raw & 0xFFF;
    if dev == 0 || dev == 0xFFF || !(fam.dev_ids.is_empty() || fam.dev_ids.contains(&dev)) {
        return Err(format!(
            "芯片 ID 0x{dev:03X} 与所选型号 {device} 不符，为避免写错选项字节已停止读保护操作，请核对芯片型号"
        ));
    }
    if let Some(core) = fam.core {
        let part = (t.read32(CPUID)? >> 4) & 0xFFF;
        if part != core {
            return Err(format!(
                "芯片内核 0x{part:03X} 与所选型号 {device} 不符，已停止读保护操作；请核对芯片型号（GD32 芯片请直接选择 GD32 型号）"
            ));
        }
    }
    let chip = Chip(fam);
    chip.check_option_layout(device, t)?;
    Ok(chip)
}

fn wait_idle(t: &mut dyn Target, addr: u32, busy: u32) -> Result<u32, String> {
    let deadline = Instant::now() + ERASE_TIMEOUT;
    let mut failures = 0;
    loop {
        match t.read32(addr) {
            Ok(v) if v & busy == 0 => return Ok(v),
            Ok(_) => failures = 0,
            Err(e) => {
                failures += 1;
                if failures > 20 {
                    return Err(format!("等待选项字节写入时失去连接：{e}"));
                }
            }
        }
        if Instant::now() >= deadline {
            return Err("等待选项字节写入超时，请给目标重新上电后重试".into());
        }
        thread::sleep(Duration::from_millis(if cfg!(test) { 0 } else { 20 }));
    }
}

/// 写入解锁密钥并确认锁位已清除；锁位仍在就不再继续。
fn unlock_reg(
    t: &mut dyn Target,
    (key_reg, k1, k2): (u32, u32, u32),
    (lock_reg, lock_bit): (u32, u32),
) -> Result<(), String> {
    if t.read32(lock_reg)? & lock_bit == 0 {
        return Ok(());
    }
    t.write32(key_reg, k1)?;
    t.write32(key_reg, k2)?;
    if t.read32(lock_reg)? & lock_bit != 0 {
        return Err("芯片拒绝解锁选项字节，请给目标重新上电后重试".into());
    }
    Ok(())
}

/// (KEYR, OPTKEYR, SR, CR, OPTR) 相对 Flash 控制器基址的偏移。
const fn optr_offsets(trustzone: bool) -> (u32, u32, u32, u32, u32) {
    if trustzone {
        (0x08, 0x10, 0x20, 0x28, 0x40)
    } else {
        (0x08, 0x0C, 0x10, 0x14, 0x20)
    }
}

impl OptionBytes {
    /// 从状态寄存器取出 (USER, DATA)。
    fn user_data(&self, obr: u32) -> (u32, u32) {
        let (user, data) = if self.f1 { (obr >> 2, obr >> 10) } else { (obr >> 8, obr >> 16) };
        (user & 0xFF, data & 0xFFFF)
    }
}

impl Chip {
    /// GD32 不能靠 DEV_ID 分辨系列，改为比较选项字节原文与状态寄存器的解码结果；
    /// 对不上说明型号选错。读不到原文或反码无效时无从比较，不作判断。
    fn check_option_layout(&self, device: &str, t: &mut dyn Target) -> Result<(), String> {
        let Layout::Bytes(ob) = self.0.layout else { return Ok(()) };
        if !self.0.prefix.starts_with("GD32") {
            return Ok(());
        }
        let (Ok(w0), Ok(w1)) = (t.read32(OB_BASE), t.read32(OB_BASE + 4)) else {
            return Ok(());
        };
        let stored = |half: u32| {
            let (v, inv) = (half & 0xFF, (half >> 8) & 0xFF);
            (v ^ inv == 0xFF || (v, inv) == (0xFF, 0xFF)).then_some(v)
        };
        let (Some(user), Some(d0), Some(d1)) = (stored(w0 >> 16), stored(w1), stored(w1 >> 16))
        else {
            return Ok(());
        };
        let (got_user, got_data) = ob.user_data(t.read32(self.0.flash + 0x1C)?);
        // USER 只有低 3 位各系列都有定义。
        if (user ^ got_user) & 7 != 0 || d0 | d1 << 8 != got_data {
            return Err(format!(
                "选项字节与所选型号 {device} 的布局不符，已停止读保护操作；请核对芯片型号，若刚改过选项字节请先给目标重新上电"
            ));
        }
        Ok(())
    }

    /// 改写选项字节会失败或留下无法自动解除的状态时，说明原因；在动芯片之前调用。
    fn check_changeable(&self, t: &mut dyn Target) -> Result<(), String> {
        let base = self.0.flash;
        match self.0.layout {
            Layout::Optcr if self.0.prefix != "STM32F2" && self.0.prefix != "STM32F7" => {
                if t.read32(base + 0x14)? >> 31 != 0 {
                    return Err(
                        "芯片启用了 PCROP 代码读出保护，请用厂商工具（如 STM32CubeProgrammer）处理后再烧录".into(),
                    );
                }
            }
            Layout::Optr { trustzone, .. } => {
                let (_, _, sr, _, optr) = optr_offsets(trustzone);
                let options = t.read32(base + optr)?;
                if trustzone && options >> 31 != 0 {
                    return Err("芯片启用了 TrustZone (TZEN=1)，读保护规则不同，请用 STM32CubeProgrammer 操作".into());
                }
                if self.0.prefix == "STM32WL" && options & (1 << 8) != 0 {
                    return Err("芯片启用了安全区 (ESE=1)，请用 STM32CubeProgrammer 操作".into());
                }
                let oem1lock = match self.0.prefix {
                    "STM32U3" | "STM32U5" => 1 << 18,
                    "STM32U0" => 1 << 20,
                    _ => 0,
                };
                if t.read32(base + sr)? & oem1lock != 0 {
                    return Err("芯片设置了 OEM1 密码，解除读保护需要该密码，请用 STM32CubeProgrammer 操作".into());
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub fn level(&self, t: &mut dyn Target) -> Result<Level, String> {
        let base = self.0.flash;
        Ok(match self.0.layout {
            // F1 式只有 1 位保护状态，相邻位是看门狗选项。
            Layout::Bytes(ob) => match (t.read32(base + 0x1C)? >> 1) & if ob.f1 { 1 } else { 3 } {
                0 => Level::Level0,
                // 这两个系列有永久的高级别保护，但状态寄存器不区分，只能看选项字节原文。
                _ if matches!(self.0.prefix, "GD32E50" | "GD32L233")
                    && t.read32(OB_BASE).is_ok_and(|v| v & 0xFF == 0xCC) =>
                {
                    Level::Level2
                }
                1 => Level::Level1,
                _ => Level::Level2,
            },
            Layout::Optcr => decode_rdp(t.read32(base + 0x14)? >> 8),
            Layout::Optr { trustzone, .. } => {
                decode_rdp(t.read32(base + optr_offsets(trustzone).4)?)
            }
            Layout::Pecr => decode_rdp(t.read32(base + 0x1C)?),
            Layout::H7 => decode_rdp(t.read32(base + 0x1C)? >> 8),
        })
    }

    /// 改写 RDP，其余选项位（看门狗、写保护、启动方式等）保持原值。
    fn program(&self, t: &mut dyn Target, lock: bool) -> Result<(), String> {
        let base = self.0.flash;
        let rdp = if lock { RDP_L1 } else { RDP_L0 };
        match self.0.layout {
            Layout::Bytes(ob) => {
                let (keyr, optkeyr, sr, cr) = (base + 4, base + 8, base + 0xC, base + 0x10);
                const OPTWRE: u32 = 1 << 9;
                // 按字编程的控制器多一个对齐错误位。
                let errors = if ob.word { 0x1C } else { 0x14 };
                let (user, data) = ob.user_data(t.read32(base + 0x1C)?);
                let wrp = t.read32(base + 0x20)?;
                unlock_reg(t, (keyr, KEY1, KEY2), (cr, 1 << 7))?;
                // 该系列的 OPTWRE 置位才表示选项字节已解锁。
                t.write32(optkeyr, KEY1)?;
                t.write32(optkeyr, KEY2)?;
                if t.read32(cr)? & OPTWRE == 0 {
                    return Err("芯片拒绝解锁选项字节，请给目标重新上电后重试".into());
                }
                t.write32(sr, errors | 0x20)?;
                t.write32(cr, OPTWRE | (1 << 5))?;
                t.write32(cr, OPTWRE | (1 << 5) | (1 << 6))?;
                wait_idle(t, sr, 1)?;
                t.write32(cr, OPTWRE)?;
                t.write32(cr, OPTWRE | (1 << 4))?;
                let rdp = u32::from(if lock { ob.closed } else { ob.open });
                let bytes = [
                    rdp,
                    user,
                    data,
                    data >> 8,
                    wrp,
                    wrp >> 8,
                    wrp >> 16,
                    wrp >> 24,
                ]
                .map(|b| b & 0xFF);
                // 写入 RDP 解锁值时芯片随即全片擦除。按半字编程时反码由硬件补齐。
                let step = if ob.word { 2 } else { 1 };
                for (i, b) in bytes[..ob.count].chunks(step).enumerate() {
                    let addr = OB_BASE + (i * step) as u32 * 2;
                    if let [lo, hi] = *b {
                        let half = |v: u32| v | (!v & 0xFF) << 8;
                        t.write32(addr, half(lo) | half(hi) << 16)?;
                    } else {
                        t.write16(addr, b[0] as u16)?;
                    }
                    if wait_idle(t, sr, 1)? & errors != 0 {
                        return Err("写入选项字节失败，芯片保持读保护状态，可重试".into());
                    }
                }
                t.write32(cr, OPTWRE)?;
                if ob.f1 {
                    t.write32(cr, 1 << 7)?;
                } else {
                    // OBL_LAUNCH 立即复位芯片，写操作本身可能报错。
                    let _ = t.write32(cr, OPTWRE | (1 << 13));
                }
            }
            Layout::Optcr => {
                let (optkeyr, sr, optcr) = (base + 8, base + 0xC, base + 0x14);
                wait_idle(t, sr, 1 << 16)?;
                unlock_reg(t, (optkeyr, OPTKEY1, OPTKEY2), (optcr, 1))?;
                let next = (t.read32(optcr)? & !0xFF03) | (rdp << 8);
                t.write32(optcr, next)?;
                t.write32(optcr, next | 2)?;
                wait_idle(t, sr, 1 << 16)?;
                t.write32(optcr, next | 1)?;
            }
            Layout::Optr { busy, trustzone } => {
                let (keyr, optkeyr, sr, cr, optr) = optr_offsets(trustzone);
                let (keyr, optkeyr, sr, cr, optr) =
                    (base + keyr, base + optkeyr, base + sr, base + cr, base + optr);
                let (clear, errors) = if trustzone { (0x20FB, 0x20F8) } else { (0xC1FB, 0x3F8) };
                wait_idle(t, sr, busy)?;
                unlock_reg(t, (keyr, KEY1, KEY2), (cr, 1 << 31))?;
                unlock_reg(t, (optkeyr, OPTKEY1, OPTKEY2), (cr, 1 << 30))?;
                t.write32(sr, clear)?;
                let next = (t.read32(optr)? & !0xFF) | rdp;
                t.write32(optr, next)?;
                t.write32(cr, 1 << 17)?;
                if wait_idle(t, sr, busy)? & errors != 0 {
                    return Err("写入选项字节失败，读保护状态未改变".into());
                }
                let _ = t.write32(cr, 1 << 27);
            }
            Layout::Pecr => {
                let (pecr, pekeyr, optkeyr, sr) = (base + 4, base + 0xC, base + 0x14, base + 0x18);
                let wprmod = t.read32(base + 0x1C)? & 0x100;
                unlock_reg(t, (pekeyr, PEKEY.0, PEKEY.1), (pecr, 1))?;
                unlock_reg(t, (optkeyr, PE_OPTKEY.0, PE_OPTKEY.1), (pecr, 1 << 2))?;
                t.write32(sr, 0xF00)?;
                let low = wprmod | rdp;
                t.write32(PECR_OB, (!low << 16) | low)?;
                if wait_idle(t, sr, 1)? & 0x700 != 0 {
                    return Err("写入选项字节失败，读保护状态未改变".into());
                }
                let _ = t.write32(pecr, 1 << 18);
            }
            Layout::H7 => {
                let (optkeyr, optcr, cur, prg, ccr) =
                    (base + 8, base + 0x18, base + 0x1C, base + 0x20, base + 0x24);
                wait_idle(t, cur, 1)?;
                unlock_reg(t, (optkeyr, OPTKEY1, OPTKEY2), (optcr, 1))?;
                let next = (t.read32(prg)? & !0xFF00) | (rdp << 8);
                t.write32(prg, next)?;
                t.write32(ccr, 1 << 30)?;
                t.write32(optcr, 2)?;
                let done = wait_idle(t, cur, 1)?;
                let _ = t.write32(optcr, 1);
                if done & (1 << 30) != 0 {
                    return Err("写入选项字节失败，读保护状态未改变".into());
                }
            }
        }
        Ok(())
    }

    fn change(&self, t: &mut dyn Target, lock: bool) -> Result<(), String> {
        // 复位后时钟回到默认的 HSI、软件看门狗已停，擦写选项字节最稳妥。
        t.reset_halt()?;
        let (reg, bits) = self.0.freeze;
        if let Ok(v) = t.read32(reg) {
            let _ = t.write32(reg, v | bits);
        }
        self.program(t, lock)?;
        thread::sleep(Duration::from_millis(if cfg!(test) { 0 } else { 200 }));
        // F1/F2/F4/F7 及同类 GD32 在系统复位时重新装载选项字节，其余系列已由 OBL_LAUNCH 触发。
        let _ = t.reset_halt();
        Ok(())
    }
}

#[derive(Debug)]
pub struct Prepared {
    chip: Option<Chip>,
    pub unlocked: bool,
}

/// 擦写之前调用：按需解除读保护；需要加锁但做不到时，在动芯片之前就报错。
pub fn prepare(
    device: &str,
    unlock: bool,
    lock: bool,
    t: &mut dyn Target,
    notify: &mut dyn FnMut(String),
) -> Result<Prepared, String> {
    if unlock || lock {
        progress::update("检查读保护", None);
    }
    let checked = identify(device, t).and_then(|chip| {
        let level = chip.level(t)?;
        if lock && level != Level::Level2 {
            chip.check_changeable(t)?;
        }
        Ok((chip, level))
    });
    let (chip, level) = match checked {
        Ok(v) => v,
        Err(e) if lock => return Err(format!("无法在烧录后加读保护，已取消烧录：{e}")),
        Err(e) => {
            if unlock {
                notify(format!("未检查读保护：{e}"));
            }
            return Ok(Prepared { chip: None, unlocked: false });
        }
    };
    match level {
        Level::Level0 => return Ok(Prepared { chip: Some(chip), unlocked: false }),
        Level::Level2 => {
            return Err("芯片处于读保护 Level 2（永久锁定），无法再用调试器烧录".into())
        }
        Level::Level1 if !unlock => {
            return Err(
                "芯片已加读保护 (RDP Level 1)，不能直接烧录。解除保护会擦除整片 Flash；确认可以擦除后，开启“烧录前自动解除读保护”（MCP 参数 unlock_protection=true）再试"
                    .into(),
            )
        }
        Level::Level1 => chip.check_changeable(t)?,
    }
    notify("芯片已加读保护，正在解除（将擦除整片 Flash）…".into());
    progress::update("解除读保护（全片擦除）", None);
    chip.change(t, false)?;
    t.reopen()
        .map_err(|e| format!("读保护解除命令已执行，但重新连接失败：{e}。请给目标重新上电后再烧录"))?;
    match chip.level(t)? {
        Level::Level0 => {
            notify("读保护已解除".into());
            Ok(Prepared { chip: Some(chip), unlocked: true })
        }
        _ => Err("读保护解除后仍显示受保护，请给目标重新上电后再烧录".into()),
    }
}

/// 只比较片内 Flash：选项字节有保留位，外部 Flash 在复位后可能尚未映射。
fn internal_flash(segments: &[Segment]) -> Vec<Segment> {
    segments
        .iter()
        .filter(|s| (0x0800_0000..0x0900_0000).contains(&s.addr))
        .cloned()
        .collect()
}

/// 烧录之后调用。加锁后无法再回读，所以先确认芯片内容正确。
pub fn lock_after_flash(
    prepared: &Prepared,
    segments: &[Segment],
    t: &mut dyn Target,
) -> Result<ProtectionReport, String> {
    let chip = prepared.chip.ok_or("未识别芯片，无法加读保护")?;
    progress::update("加锁前回读校验", None);
    let internal = internal_flash(segments);
    if !internal.is_empty() && !firmware::matches_target(&internal, |a, n| t.read_flash(a, n)) {
        return Err("回读校验与固件不一致，未加读保护，请重新烧录".into());
    }
    progress::update("写入读保护", None);
    chip.change(t, true)?;
    let confirmed = match t.reopen().and_then(|()| chip.level(t)) {
        Ok(Level::Level0) => return Err("固件已烧录，但读保护没有生效，请重试".into()),
        Ok(_) => true,
        Err(_) => false,
    };
    Ok(ProtectionReport {
        unlocked: prepared.unlocked,
        locked: true,
        power_cycle_required: true,
        note: Some(if confirmed {
            POWER_CYCLE_NOTE.into()
        } else {
            format!("{POWER_CYCLE_NOTE}。加锁后未能重新连接确认，出厂前请抽查读保护状态")
        }),
    })
}

pub fn unlocked_report(prepared: &Prepared) -> Option<ProtectionReport> {
    prepared.unlocked.then(|| ProtectionReport {
        unlocked: true,
        locked: false,
        power_cycle_required: false,
        note: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn watchdog_registers_agree_with_chip_table() {
        for fam in FAMILIES {
            let table = crate::chip::lookup(Some(fam.prefix)).freeze_registers();
            assert!(table.contains(&fam.freeze), "{}: {:x?} 不在 {table:x?}", fam.prefix, fam.freeze);
        }
        assert!(check_supported("STM32F407ZG").is_ok());
        assert!(check_supported("STM32H563ZI").unwrap_err().contains("产品生命周期"));
    }

    /// 按各系列手册行为模拟 Flash 控制器：密钥错误不解锁、上锁时忽略写入、
    /// 选项字节在复位/OBL 后才装载、Level 1 → 0 触发全片擦除。
    struct Sim {
        fam: &'static Family,
        regs: HashMap<u32, u32>,
        /// 非易失的选项内容；Bytes 系列为 8 个字节，其余为单个字。
        nv: u32,
        ob: [u8; 8],
        flash: Vec<u8>,
        last_key: HashMap<u32, u32>,
        idcode: u32,
        reopens: u32,
        reopen_fails: bool,
        ignore_options: bool,
        option_writes: u32,
        core: u32,
        /// 受保护时能否读到选项字节原文（部分芯片读不到）。
        ob_readable: bool,
        writes: Vec<(u32, u32)>,
    }

    impl Sim {
        fn new(prefix: &str, protected: bool) -> Self {
            let fam = FAMILIES.iter().find(|f| f.prefix == prefix).unwrap();
            let rdp: u32 = if protected { 0x00 } else { Self::open_code(fam) };
            // 其余选项位取非默认值，用来确认没有被改动。
            let nv = match fam.layout {
                Layout::Optcr => 0x0FFF_00CC | (rdp << 8),
                Layout::H7 => 0x13C6_00D0 | (rdp << 8),
                Layout::Pecr => 0x0070_0100 | rdp,
                // TZEN=0；WL 另要求 ESE=0。
                Layout::Optr { .. } => 0x5BEF_E000 | rdp,
                _ => 0xDBEF_E100 | rdp,
            };
            let mut s = Sim {
                fam,
                regs: HashMap::new(),
                nv,
                ob: [rdp as u8, 0xF6, 0x12, 0x34, 0xFE, 0xFD, 0xFB, 0xF7],
                core: fam.core.unwrap_or(0xC24),
                ob_readable: true,
                writes: Vec::new(),
                flash: vec![0x5A; 64],
                last_key: HashMap::new(),
                idcode: 0x1000_0000 | fam.dev_ids.first().unwrap_or(&0x410),
                reopens: 0,
                reopen_fails: false,
                ignore_options: false,
                option_writes: 0,
            };
            s.load();
            s
        }

        fn open_code(fam: &Family) -> u32 {
            match fam.layout {
                Layout::Bytes(_) if !matches!(fam.prefix, "STM32F0" | "STM32F3") => 0xA5,
                _ => 0xAA,
            }
        }

        fn ob_word(&self, i: usize) -> u32 {
            let half = |b: u8| u32::from(b) | u32::from(if b == 0xFF { 0xFF } else { !b }) << 8;
            half(self.ob[i * 2]) | half(self.ob[i * 2 + 1]) << 16
        }

        fn get(&self, off: u32) -> u32 {
            *self.regs.get(&(self.fam.flash + off)).unwrap_or(&0)
        }
        fn set(&mut self, off: u32, v: u32) {
            self.regs.insert(self.fam.flash + off, v);
        }

        fn load(&mut self) {
            match self.fam.layout {
                Layout::Bytes(l) => {
                    let o = self.ob.map(u32::from);
                    let open = Self::open_code(self.fam);
                    let obr = if l.f1 {
                        u32::from(o[0] != open) << 1 | o[1] << 2 | o[2] << 10 | o[3] << 18
                    } else {
                        let l = match o[0] {
                            v if v == open => 0,
                            0xCC => 3,
                            _ => 1,
                        };
                        l << 1 | o[1] << 8 | o[2] << 16 | o[3] << 24
                    };
                    self.set(0x1C, obr);
                    let high = if l_count(self.fam) == 8 { o[6] << 16 | o[7] << 24 } else { 0 };
                    self.set(0x20, o[4] | o[5] << 8 | high);
                    self.set(0x10, 1 << 7);
                }
                Layout::Optcr => self.set(0x14, self.nv | 1),
                Layout::Optr { trustzone, .. } => {
                    let (_, _, _, cr, optr) = optr_offsets(trustzone);
                    self.set(optr, self.nv);
                    self.set(cr, 0xC000_0000);
                }
                Layout::Pecr => {
                    self.set(0x1C, self.nv);
                    self.set(4, 7);
                }
                Layout::H7 => {
                    self.set(0x1C, self.nv);
                    self.set(0x20, self.nv);
                    self.set(0x18, 1);
                }
            }
            self.last_key.clear();
        }

        fn commit(&mut self, old_rdp: u32, new_rdp: u32) {
            assert_ne!(new_rdp & 0xFF, 0xCC, "绝不能写入 Level 2");
            self.option_writes += 1;
            let open = Self::open_code(self.fam);
            if old_rdp & 0xFF != open && new_rdp & 0xFF == open {
                self.flash.fill(0xFF);
            }
        }

        fn protected(&self) -> bool {
            match self.fam.layout {
                Layout::Bytes(_) => (self.get(0x1C) >> 1) & 1 != 0,
                Layout::Optcr | Layout::H7 => (self.nv >> 8) & 0xFF != 0xAA,
                _ => self.nv & 0xFF != 0xAA,
            }
        }

        fn program_ob(&mut self, i: usize, v: u8) {
            assert_eq!(self.get(0x10) & 0x210, 0x210, "未开启选项字节编程");
            assert!(i < l_count(self.fam), "写到了不存在的选项字节");
            assert_eq!(self.ob[i], 0xFF, "选项字节必须先擦除");
            if i == 0 {
                let was = if self.protected() { 0 } else { Self::open_code(self.fam) };
                self.commit(was, v.into());
            }
            self.ob[i] = v;
        }

        fn write_optr(&mut self, addr: u32, off: u32, v: u32, tz: bool) -> Result<(), String> {
            let (keyr, optkeyr, _, cr, optr) = optr_offsets(tz);
            let locks = self.get(cr);
            if off == keyr && self.key(addr, v, KEY1, KEY2) {
                self.set(cr, locks & !(1 << 31));
            } else if off == optkeyr && self.key(addr, v, OPTKEY1, OPTKEY2) && locks >> 31 == 0 {
                self.set(cr, locks & !(1 << 30));
            } else if off == optr && locks & (1 << 30) == 0 {
                self.set(optr, v);
            } else if off == cr && locks & (1 << 30) == 0 {
                if v & (1 << 17) != 0 {
                    let next = self.get(optr);
                    self.commit(self.nv, next);
                    self.nv = next;
                }
                if v & (1 << 27) != 0 {
                    self.load();
                    return Err("复位导致连接断开".into());
                }
            }
            Ok(())
        }

        /// 返回 true 表示这一对密钥顺序正确。
        fn key(&mut self, addr: u32, v: u32, k1: u32, k2: u32) -> bool {
            let ok = self.last_key.get(&addr) == Some(&k1) && v == k2;
            self.last_key.insert(addr, v);
            ok
        }
    }

    impl Target for Sim {
        fn read32(&mut self, addr: u32) -> Result<u32, String> {
            if addr == self.fam.idcode {
                return Ok(self.idcode);
            }
            if addr == CPUID {
                return Ok(0x410F_0001 | self.core << 4);
            }
            if (OB_BASE..OB_BASE + 16).contains(&addr) && matches!(self.fam.layout, Layout::Bytes(_)) {
                if self.protected() && !self.ob_readable {
                    return Err("读保护".into());
                }
                return Ok(self.ob_word(((addr - OB_BASE) / 4) as usize));
            }
            Ok(*self.regs.get(&addr).unwrap_or(&0))
        }

        fn write32(&mut self, addr: u32, v: u32) -> Result<(), String> {
            self.writes.push((addr, v));
            if (OB_BASE..OB_BASE + 16).contains(&addr) {
                let Layout::Bytes(OptionBytes { word: true, .. }) = self.fam.layout else {
                    panic!("该系列不支持按字编程选项字节");
                };
                let i = ((addr - OB_BASE) / 2) as usize;
                for (i, half) in [(i, v & 0xFFFF), (i + 1, v >> 16)] {
                    assert_eq!((half ^ half >> 8) & 0xFF, 0xFF, "反码不正确");
                    self.program_ob(i, half as u8);
                }
                return Ok(());
            }
            let off = addr.wrapping_sub(self.fam.flash);
            if let Layout::Optr { trustzone, .. } = self.fam.layout {
                return self.write_optr(addr, off, v, trustzone);
            }
            match (self.fam.layout, off) {
                (Layout::Bytes(_), 0x4) => {
                    if self.key(addr, v, KEY1, KEY2) {
                        self.set(0x10, self.get(0x10) & !(1 << 7));
                    }
                }
                (Layout::Bytes(_), 0x8) => {
                    if self.key(addr, v, KEY1, KEY2) && self.get(0x10) & (1 << 7) == 0 {
                        self.set(0x10, self.get(0x10) | (1 << 9));
                    }
                }
                (Layout::Bytes(l), 0x10) => {
                    let cr = self.get(0x10);
                    assert_eq!(cr & (1 << 7), 0, "上锁后写 CR 会触发硬件错误");
                    if v & 0x60 == 0x60 && cr & (1 << 9) != 0 {
                        self.ob = [0xFF; 8];
                    }
                    self.set(0x10, v);
                    if !l.f1 && v & (1 << 13) != 0 {
                        self.load();
                        return Err("复位导致连接断开".into());
                    }
                }
                (Layout::Optcr, 0x8) => {
                    if self.key(addr, v, OPTKEY1, OPTKEY2) {
                        self.set(0x14, self.get(0x14) & !1);
                    }
                }
                (Layout::Optcr, 0x14) if self.get(0x14) & 1 == 0 => {
                    if v & 2 != 0 && !self.ignore_options {
                        self.commit(self.nv >> 8, v >> 8);
                        self.nv = v & !3;
                    }
                    self.set(0x14, v & !2);
                }
                (Layout::Pecr, 0xC) => {
                    if self.key(addr, v, PEKEY.0, PEKEY.1) {
                        self.set(4, self.get(4) & !1);
                    }
                }
                (Layout::Pecr, 0x14) => {
                    if self.key(addr, v, PE_OPTKEY.0, PE_OPTKEY.1) && self.get(4) & 1 == 0 {
                        self.set(4, self.get(4) & !4);
                    }
                }
                (Layout::Pecr, 0x4) if v & (1 << 18) != 0 && self.get(4) & 4 == 0 => {
                    self.load();
                    return Err("复位导致连接断开".into());
                }
                (Layout::Pecr, _) if addr == PECR_OB => {
                    assert_eq!(self.get(4) & 4, 0, "选项字节未解锁");
                    assert_eq!(v >> 16, !v & 0xFFFF, "反码不正确");
                    self.commit(self.nv, v);
                    self.nv = (self.nv & 0xFFFF_0000) | (v & 0xFFFF);
                }
                (Layout::H7, 0x8) => {
                    if self.key(addr, v, OPTKEY1, OPTKEY2) {
                        self.set(0x18, self.get(0x18) & !1);
                    }
                }
                (Layout::H7, 0x20) if self.get(0x18) & 1 == 0 => self.set(0x20, v),
                (Layout::H7, 0x18) if self.get(0x18) & 1 == 0 => {
                    if v & 2 != 0 {
                        let next = self.get(0x20);
                        self.commit(self.nv >> 8, next >> 8);
                        self.nv = next;
                        self.set(0x1C, next);
                    }
                    self.set(0x18, v & 1);
                }
                _ => {}
            }
            Ok(())
        }

        fn write16(&mut self, addr: u32, v: u16) -> Result<(), String> {
            let Layout::Bytes(OptionBytes { word: false, .. }) = self.fam.layout else {
                panic!("该系列不支持按半字编程选项字节");
            };
            self.program_ob(((addr - OB_BASE) / 2) as usize, v as u8);
            Ok(())
        }

        fn read_flash(&mut self, _addr: u32, len: usize) -> Result<Vec<u8>, String> {
            if self.protected() {
                return Err("读保护".into());
            }
            Ok(self.flash[..len].to_vec())
        }

        fn reset_halt(&mut self) -> Result<(), String> {
            // F0/F3/G0/L4 等只有上电或 OBL_LAUNCH 才重新装载，漏掉触发会在这里暴露。
            if matches!(self.fam.layout, Layout::Bytes(OptionBytes { f1: true, .. }) | Layout::Optcr) {
                self.load();
            }
            Ok(())
        }

        fn reopen(&mut self) -> Result<(), String> {
            self.reopens += 1;
            if self.reopen_fails {
                Err("无法连接".into())
            } else {
                Ok(())
            }
        }
    }

    fn l_count(fam: &Family) -> usize {
        match fam.layout {
            Layout::Bytes(l) => l.count,
            _ => 0,
        }
    }
    fn device(prefix: &str) -> String {
        format!("{prefix}xxxx")
    }
    fn image() -> Vec<Segment> {
        vec![
            Segment { addr: 0x0800_0000, data: vec![0x5A; 64] },
            // HEX 自带的选项字节段不参与回读比较。
            Segment { addr: 0x1FFF_F800, data: vec![0; 4] },
        ]
    }
    fn prep(s: &mut Sim, unlock: bool, lock: bool) -> Result<Prepared, String> {
        let dev = device(s.fam.prefix);
        prepare(&dev, unlock, lock, s, &mut |_| {})
    }

    #[test]
    fn every_family_unlocks_flashes_and_relocks_keeping_other_options() {
        for fam in FAMILIES {
            let name = fam.prefix;
            let mut s = Sim::new(name, true);
            let (nv0, ob0) = (s.nv, s.ob);
            assert!(s.protected(), "{name}");
            let p = prep(&mut s, true, true).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(p.unlocked && !s.protected(), "{name}");
            assert!(s.flash.iter().all(|b| *b == 0xFF), "{name} 解除保护应全片擦除");
            s.flash.fill(0x5A);
            let r = lock_after_flash(&p, &image(), &mut s).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(r.locked && r.unlocked && r.power_cycle_required, "{name}");
            assert!(s.protected(), "{name}");
            assert_eq!(prep(&mut s, false, false).unwrap_err().contains("Level 1"), true, "{name}");
            // 固件仍在，除 RDP 外的选项位原样保留。
            assert!(s.flash.iter().all(|b| *b == 0x5A), "{name}");
            let mask = match fam.layout {
                Layout::Optcr | Layout::H7 => !0xFF00,
                _ => !0xFF,
            };
            assert_eq!(s.nv & mask, nv0 & mask, "{name}");
            let n = l_count(fam).max(1);
            assert_eq!(s.ob[1..n], ob0[1..n], "{name}");
        }
    }

    #[test]
    fn protected_chip_is_never_erased_without_permission() {
        for fam in FAMILIES {
            let mut s = Sim::new(fam.prefix, true);
            let err = prep(&mut s, false, true).unwrap_err();
            assert!(err.contains("擦除整片"), "{err}");
            assert_eq!(s.option_writes, 0);
            assert!(s.flash.iter().all(|b| *b == 0x5A));
            // 未受保护的芯片即使开启自动解除也不动选项字节。
            let mut open = Sim::new(fam.prefix, false);
            assert!(!prep(&mut open, true, false).unwrap().unlocked);
            assert_eq!(open.option_writes, 0);
        }
    }

    #[test]
    fn wrong_or_unsupported_chips_are_rejected_before_any_write() {
        // 型号选成 F4，实际是 F1。
        let mut s = Sim::new("STM32F4", true);
        s.idcode = 0x2003_6410;
        assert!(prep(&mut s, true, true).unwrap_err().contains("不符"));
        assert!(prep(&mut s, true, false).unwrap().chip.is_none());
        // GD32F3x0 与 STM32F103 共用 DEV_ID。
        let mut gd = Sim::new("STM32F1", true);
        gd.idcode = 0x1704_0410;
        assert!(prep(&mut gd, true, true).unwrap_err().contains("GD32F3x0"));
        // Cortex-M4 的 GD32F303 / E103 选成 STM32F103。
        let mut m4 = Sim::new("STM32F1", true);
        m4.core = M4;
        assert!(prep(&mut m4, true, true).unwrap_err().contains("内核"));
        assert_eq!(m4.option_writes, 0);
        // PCROP 不自动处理。
        let mut pcrop = Sim::new("STM32F4", true);
        pcrop.nv |= 1 << 31;
        pcrop.load();
        assert!(prep(&mut pcrop, true, false).unwrap_err().contains("PCROP"));
        for s in [&s, &gd, &pcrop] {
            assert_eq!(s.option_writes, 0);
        }
        for dev in [
            "STM32H503RB", "STM32H7S3L8", "STM32WB55RG", "STM32WB09KE", "STM32WBA52CG", "STM32WL33CC",
            "STM32N657X0", "GD32VF103CB", "GD32W515PI", "GD32H759IM", "nRF52840_xxAA",
        ] {
            let mut any = Sim::new("STM32H7", false);
            let run = |s: &mut Sim, lock| prepare(dev, true, lock, s, &mut |_| {});
            assert!(run(&mut any, true).unwrap_err().contains("暂不支持"), "{dev}");
            assert!(run(&mut any, false).unwrap().chip.is_none(), "{dev}");
        }
    }

    #[test]
    fn gd32_model_mixups_are_caught_by_revision_core_or_option_layout() {
        // 同为 Cortex-M3、版本号也没认出时，靠选项字节原文与状态寄存器对不上发现选错。
        for (chip, chosen) in [("GD32F13", "GD32F103C8"), ("GD32F10", "GD32F130C8"), ("GD32F30", "GD32F330C8")] {
            for default_options in [false, true] {
                let mut s = Sim::new(chip, false);
                if default_options {
                    s.ob[1..].fill(0xFF);
                    s.load();
                }
                let err = prepare(chosen, true, true, &mut s, &mut |_| {}).unwrap_err();
                assert!(err.contains("布局不符"), "{chip} → {chosen}: {err}");
                assert_eq!(s.writes, [], "{chip}");
            }
        }
        let mut rev = Sim::new("GD32F10", true);
        rev.idcode = 0x1303_0410;
        assert!(prep(&mut rev, true, true).unwrap_err().contains("GD32F1x0"));
        let mut ok = Sim::new("GD32F13", true);
        ok.idcode = 0x1303_0410;
        assert!(prep(&mut ok, true, true).unwrap().unlocked);
        let mut core = Sim::new("GD32E50", true);
        core.core = M4;
        assert!(prep(&mut core, true, true).unwrap_err().contains("内核"));
        // 受保护时读不到选项字节原文，不影响解除。
        for fam in FAMILIES.iter().filter(|f| f.prefix.starts_with("GD32")) {
            let mut s = Sim::new(fam.prefix, true);
            s.ob_readable = false;
            assert!(prep(&mut s, true, false).unwrap().unlocked, "{}", fam.prefix);
        }
        for prefix in ["GD32E50", "GD32L233", "GD32F33", "GD32E23"] {
            let mut s = Sim::new(prefix, true);
            s.ob[0] = 0xCC;
            s.load();
            assert!(prep(&mut s, true, true).unwrap_err().contains("Level 2"), "{prefix}");
            assert_eq!(s.writes, []);
        }
    }

    #[test]
    fn trustzone_oem_password_and_secure_area_block_before_flashing() {
        let cases: &[(&str, u32, u32, &str)] = &[
            ("STM32L5", 1 << 31, 0, "TrustZone"),
            ("STM32U5", 1 << 31, 0, "TrustZone"),
            ("STM32U3", 0, 1 << 18, "OEM1"),
            ("STM32U5", 0, 1 << 18, "OEM1"),
            ("STM32U0", 0, 1 << 20, "OEM1"),
            ("STM32WL", 1 << 8, 0, "ESE"),
            ("GD32F450", 1 << 31, 0, "PCROP"),
        ];
        for &(prefix, option, status, expect) in cases {
            for protected in [true, false] {
                let mut s = Sim::new(prefix, protected);
                s.nv |= option;
                s.load();
                let sr = match s.fam.layout {
                    Layout::Optr { trustzone, .. } => optr_offsets(trustzone).2,
                    _ => 0xC,
                };
                s.set(sr, status);
                assert!(prep(&mut s, true, true).unwrap_err().contains(expect), "{prefix}");
                // 只要求解除、芯片又没有保护时，不妨碍正常烧录。
                assert_eq!(prep(&mut s, true, false).is_ok(), !protected, "{prefix}");
                assert_eq!(s.writes, [], "{prefix}");
            }
        }
    }

    /// 地址与 SEGGER 官方 STM32{L5,U5,WL}_Lock.jlink 逐项一致。
    #[test]
    fn option_register_addresses_match_vendor_scripts() {
        for (prefix, keyr, optkeyr, cr, optr) in [
            ("STM32L5", 0x4002_2008, 0x4002_2010, 0x4002_2028, 0x4002_2040),
            ("STM32U5", 0x4002_2008, 0x4002_2010, 0x4002_2028, 0x4002_2040),
            ("STM32WL", 0x5800_4008, 0x5800_400C, 0x5800_4014, 0x5800_4020),
        ] {
            let mut s = Sim::new(prefix, false);
            let next = (s.nv & !0xFF) | 0xBB;
            let p = prep(&mut s, false, true).unwrap();
            lock_after_flash(&p, &image(), &mut s).unwrap();
            let expected = [
                (keyr, KEY1),
                (keyr, KEY2),
                (optkeyr, OPTKEY1),
                (optkeyr, OPTKEY2),
                (optr, next),
                (cr, 0x0002_0000),
                (cr, 0x0800_0000),
            ];
            let got: Vec<_> =
                s.writes.iter().filter(|w| expected.iter().any(|e| e.0 == w.0)).copied().collect();
            assert_eq!(got, expected, "{prefix}");
        }
    }

    #[test]
    fn level2_is_reported_and_locking_failures_are_not_hidden() {
        let mut l2 = Sim::new("STM32F4", true);
        l2.nv = (l2.nv & !0xFF00) | 0xCC00;
        l2.load();
        assert!(prep(&mut l2, true, true).unwrap_err().contains("Level 2"));
        assert_eq!(l2.option_writes, 0);

        // 烧录内容不对时不加锁，否则以后再也读不出来核对。
        let mut s = Sim::new("STM32G0", false);
        let p = prep(&mut s, false, true).unwrap();
        s.flash[3] = 0;
        assert!(lock_after_flash(&p, &image(), &mut s).unwrap_err().contains("不一致"));
        assert!(!s.protected());

        // 芯片没有接受选项字节：必须报错，不能当作已加锁。
        let mut dead = Sim::new("STM32F4", false);
        let p = prep(&mut dead, false, true).unwrap();
        dead.ignore_options = true;
        assert!(lock_after_flash(&p, &image(), &mut dead).unwrap_err().contains("没有生效"));

        // 加锁后重连失败：如实说明尚未确认。
        let mut s = Sim::new("STM32L4", false);
        let p = prep(&mut s, false, true).unwrap();
        s.reopen_fails = true;
        let r = lock_after_flash(&p, &image(), &mut s).unwrap();
        assert!(r.note.unwrap().contains("未能重新连接确认"));
        assert!(s.protected());
    }
}
