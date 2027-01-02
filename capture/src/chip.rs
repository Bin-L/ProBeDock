//! 各系列芯片的差异：内核、复位原因寄存器、调试暂停时冻结看门狗的寄存器。
//! 地址与位定义取自 ST CMSIS 头文件和 GD32 固件库；没有核对过的系列留空，不做猜测。

use crate::jlink::{ReadWord, WriteWord};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arch {
    /// 内核名称，如 `Cortex-M33`。
    CortexM(&'static str),
    Esp32,
    RiscV,
    /// 未填写型号，或型号不在表中。
    Unknown,
}

type Flags = &'static [(u32, &'static str)];

#[derive(Debug)]
pub struct Series {
    prefixes: &'static [&'static str],
    pub arch: Arch,
    reset: Option<(u32, Flags)>,
    /// (寄存器, 位)
    freeze: &'static [(u32, u32)],
    /// 访问 DBGMCU 前需要打开的时钟。
    dbg_clock: Option<(u32, u32)>,
}

macro_rules! std_flags {
    ($($extra:expr),*) => {
        &[
            (31, "LPWR (低功耗复位)"),
            (30, "WWDG (窗口看门狗复位)"),
            (29, "IWDG (独立看门狗复位)"),
            (28, "SFT (软件复位)"),
            (26, "PIN (NRST 引脚复位)"),
            $($extra),*
        ]
    };
}

const POR: (u32, &str) = (27, "POR/PDR (上电/掉电复位)");
const PWR: (u32, &str) = (27, "PWR (上电/掉电/欠压复位)");
/// 这些系列没有单独的上电标志，上电同样置位 BOR。
const BOR_POWER: (u32, &str) = (27, "BOR (上电或欠压复位)");
const BOR: (u32, &str) = (25, "BOR (欠压复位)");
const OBL: (u32, &str) = (25, "OBL (重新装载选项字节)");
const FW: (u32, &str) = (24, "FW (防火墙复位)");

const F_BASIC: Flags = std_flags![POR];
const F_POR_BOR: Flags = std_flags![POR, BOR];
const F_POR_OBL: Flags = std_flags![POR, OBL];
const F_POR_OBL_FW: Flags = std_flags![POR, OBL, FW];
const F_PWR_OBL: Flags = std_flags![PWR, OBL];
const F_BORP: Flags = std_flags![BOR_POWER];
const F_BORP_OBL: Flags = std_flags![BOR_POWER, OBL];
const F_BORP_OBL_FW: Flags = std_flags![BOR_POWER, OBL, FW];
/// H7 的标志整体下移，与其他系列不同。
const F_H7: Flags = &[
    (30, "LPWR (低功耗复位)"),
    (28, "WWDG (窗口看门狗复位)"),
    (26, "IWDG (独立看门狗复位)"),
    (24, "SFT (软件复位)"),
    (23, "POR/PDR (上电/掉电复位)"),
    (22, "PIN (NRST 引脚复位)"),
    (21, "BOR (欠压复位)"),
];

/// WB0 / WL3 沿用蓝牙芯片的布局，只有一个看门狗标志。
const F_BLUENRG: Flags = &[
    (30, "LOCKUP (内核锁死复位)"),
    (29, "WDG (看门狗复位)"),
    (28, "SFT (软件复位)"),
    (27, "POR/BOR (上电或欠压复位)"),
    (26, "PAD (复位引脚)"),
];
const F_GD_V12: Flags = std_flags![POR, (23, "V12 (内核电源复位)")];

const WDG: u32 = (1 << 11) | (1 << 12);
const WDG_CR: u32 = (1 << 8) | (1 << 9);
const M4_FZ: &[(u32, u32)] = &[(0xE004_2008, WDG)];
const M0_FZ: &[(u32, u32)] = &[(0x4001_5808, WDG)];
const V8_FZ: &[(u32, u32)] = &[(0xE004_4008, WDG)];
const WB_FZ: &[(u32, u32)] = &[(0xE004_203C, WDG)];
const F1_FZ: &[(u32, u32)] = &[(0xE004_2004, WDG_CR)];

const fn series(
    prefixes: &'static [&'static str],
    core: &'static str,
    reset: Option<(u32, Flags)>,
    freeze: &'static [(u32, u32)],
) -> Series {
    Series { prefixes, arch: Arch::CortexM(core), reset, freeze, dbg_clock: None }
}

const fn clocked(s: Series, reg: u32, bit: u32) -> Series {
    Series { dbg_clock: Some((reg, 1 << bit)), ..s }
}

const fn riscv(prefixes: &'static [&'static str]) -> Series {
    Series { prefixes, arch: Arch::RiscV, reset: None, freeze: &[], dbg_clock: None }
}

const M0: &str = "Cortex-M0";
const M0P: &str = "Cortex-M0+";
const M3: &str = "Cortex-M3";
const M4: &str = "Cortex-M4";
const M7: &str = "Cortex-M7";
const M23: &str = "Cortex-M23";
const M33: &str = "Cortex-M33";

/// 前缀有重叠时，更具体的写在前面。
const SERIES: &[Series] = &[
    clocked(series(&["STM32F0"], M0, Some((0x4002_1024, F_POR_OBL)), M0_FZ), 0x4002_1018, 22),
    series(&["STM32F1"], M3, Some((0x4002_1024, F_BASIC)), F1_FZ),
    series(&["STM32F2"], M3, Some((0x4002_3874, F_POR_BOR)), M4_FZ),
    series(&["STM32F3"], M4, Some((0x4002_1024, F_POR_OBL)), M4_FZ),
    series(&["STM32F4"], M4, Some((0x4002_3874, F_POR_BOR)), M4_FZ),
    series(&["STM32F7"], M7, Some((0x4002_3874, F_POR_BOR)), M4_FZ),
    clocked(series(&["STM32G0"], M0P, Some((0x4002_1060, F_PWR_OBL)), M0_FZ), 0x4002_103C, 27),
    clocked(series(&["STM32C0"], M0P, Some((0x4002_1060, F_PWR_OBL)), M0_FZ), 0x4002_103C, 27),
    series(&["STM32G4"], M4, Some((0x4002_1094, F_BORP_OBL)), M4_FZ),
    clocked(series(&["STM32L0"], M0P, Some((0x4002_1050, F_POR_OBL_FW)), M0_FZ), 0x4002_1034, 22),
    series(&["STM32L1"], M3, Some((0x4002_3834, F_POR_OBL)), M4_FZ),
    series(&["STM32L4"], M4, Some((0x4002_1094, F_BORP_OBL_FW)), M4_FZ),
    series(&["STM32L5"], M33, Some((0x4002_1094, F_BORP_OBL)), V8_FZ),
    clocked(series(&["STM32U0"], M0P, Some((0x4002_1094, F_PWR_OBL)), M0_FZ), 0x4002_1050, 0),
    series(&["STM32U3"], M33, Some((0x4003_0D14, F_BORP_OBL)), V8_FZ),
    series(&["STM32U5"], M33, Some((0x4602_0CF4, F_BORP_OBL)), V8_FZ),
    series(&["STM32H5"], M33, Some((0x4402_0CF4, F_BORP)), &[(0x4402_4008, WDG)]),
    series(
        &["STM32H7R", "STM32H7S"],
        M7,
        Some((0x5802_4530, F_H7)),
        &[(0x5C00_103C, 1 << 11), (0x5C00_1054, 1 << 18)],
    ),
    series(
        &["STM32H7A", "STM32H7B"],
        M7,
        Some((0x5802_4530, F_H7)),
        &[(0x5C00_1034, 1 << 6), (0x5C00_1054, 1 << 18)],
    ),
    series(
        &["STM32H7"],
        M7,
        Some((0x5802_44D0, F_H7)),
        &[(0x5C00_1034, 1 << 6), (0x5C00_1054, 1 << 18)],
    ),
    series(&["STM32WBA"], M33, Some((0x4602_0CF4, F_BORP_OBL)), V8_FZ),
    series(&["STM32WB0"], M0P, Some((0x4840_0094, F_BLUENRG)), &[]),
    series(&["STM32WB"], M4, Some((0x5800_0094, F_BORP_OBL)), WB_FZ),
    series(&["STM32WL3"], M0P, Some((0x4840_0094, F_BLUENRG)), &[(0x4000_8004, 1 << 14)]),
    series(&["STM32WL"], M4, Some((0x5800_0094, F_BORP_OBL)), WB_FZ),
    // N6 通常运行在安全态，调试器从非安全地址读到的可能是 0，不适配以免误导。
    series(&["STM32N6"], "Cortex-M55", None, &[]),
    riscv(&["GD32VF", "GD32VW", "CH32V", "CH32X", "CH32L1"]),
    series(&["GD32F10", "GD32F20"], M3, Some((0x4002_1024, F_BASIC)), F1_FZ),
    series(&["GD32F13", "GD32F15", "GD32F17", "GD32F19"], M3, Some((0x4002_1024, F_POR_OBL)), F1_FZ),
    series(&["GD32F30", "GD32C10"], M4, Some((0x4002_1024, F_BASIC)), F1_FZ),
    series(&["GD32F31", "GD32F33", "GD32F35"], M4, Some((0x4002_1024, F_POR_OBL)), F1_FZ),
    series(&["GD32F403", "GD32E10"], M4, Some((0x4002_1024, F_BASIC)), F1_FZ),
    series(&["GD32F4"], M4, Some((0x4002_3874, F_POR_BOR)), M4_FZ),
    series(&["GD32E50"], M33, Some((0x4002_1024, F_POR_BOR)), &[(0xE004_4004, WDG_CR)]),
    series(&["GD32E23"], M23, Some((0x4002_1024, F_POR_OBL)), &[(0x4001_5804, WDG_CR)]),
    series(&["GD32L233"], M23, Some((0x4002_1024, F_GD_V12)), &[(0x4001_5804, WDG_CR)]),
];

static ESP32: Series =
    Series { prefixes: &["ESP32"], arch: Arch::Esp32, reset: None, freeze: &[], dbg_clock: None };
static UNKNOWN: Series =
    Series { prefixes: &[""], arch: Arch::Unknown, reset: None, freeze: &[], dbg_clock: None };

pub fn lookup(device: Option<&str>) -> &'static Series {
    let name = device.unwrap_or_default().trim().to_ascii_uppercase();
    if crate::espidf::idf_target_name(&name).is_some() {
        return &ESP32;
    }
    SERIES
        .iter()
        .find(|s| s.prefixes.iter().any(|p| name.starts_with(p)))
        .unwrap_or(&UNKNOWN)
}

impl Series {
    /// 型号所属系列，如 `STM32H5`；未收录时为 None。
    pub fn family(&self, device: Option<&str>) -> Option<&'static str> {
        let name = device.unwrap_or_default().trim().to_ascii_uppercase();
        self.prefixes.iter().copied().find(|p| !p.is_empty() && name.starts_with(p))
    }

    pub fn reads_reset_reason(&self) -> bool {
        self.reset.is_some()
    }

    pub fn freezes_watchdog(&self) -> bool {
        !self.freeze.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn freeze_registers(&self) -> &'static [(u32, u32)] {
        self.freeze
    }
}

/// 最近的复位原因。标志会一直累积到程序把它清除，因此可能同时出现几个。
pub fn read_reset_reason(
    device: Option<&str>,
    read: &mut dyn FnMut(u32) -> Result<u32, String>,
) -> Option<String> {
    let (reg, flags) = lookup(device).reset?;
    let value = read(reg).ok()?;
    let hit: Vec<&str> = flags.iter().filter(|(bit, _)| value & (1 << bit) != 0).map(|(_, n)| *n).collect();
    Some(if hit.is_empty() {
        "没有复位标志（程序可能在启动时已清除）".into()
    } else {
        hit.join(" + ")
    })
}

/// 调试暂停期间冻结独立 / 窗口看门狗，避免芯片在断点或取样时被自己复位。
pub fn freeze_watchdogs(device: Option<&str>, read: ReadWord<'_>, write: WriteWord<'_>) {
    let s = lookup(device);
    if s.freeze.is_empty() {
        return;
    }
    let mut set = |reg: u32, bits: u32| {
        if let Ok(cur) = read(reg) {
            if cur & bits != bits {
                let _ = write(reg, cur | bits);
            }
        }
    };
    if let Some((reg, bit)) = s.dbg_clock {
        set(reg, bit);
    }
    for &(reg, bits) in s.freeze {
        set(reg, bits);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    fn reason(device: &str, at: u32, value: u32) -> Option<String> {
        read_reset_reason(Some(device), &mut |a| if a == at { Ok(value) } else { Err("地址不对".into()) })
    }

    #[test]
    fn decodes_reset_reason_per_family() {
        // IWDG：多数系列在 29 位，H7 在 26 位（在其他系列里是 NRST）。
        for (dev, reg) in [
            ("STM32H563ZI", 0x4402_0CF4),
            ("stm32f407zg", 0x4002_3874),
            ("STM32F103C8", 0x4002_1024),
            ("STM32G071RB", 0x4002_1060),
            ("STM32U575ZI", 0x4602_0CF4),
            ("GD32F303RC", 0x4002_1024),
            ("GD32F450ZI", 0x4002_3874),
        ] {
            assert_eq!(reason(dev, reg, 1 << 29).as_deref(), Some("IWDG (独立看门狗复位)"), "{dev}");
        }
        assert_eq!(reason("STM32H743VI", 0x5802_44D0, 1 << 26).as_deref(), Some("IWDG (独立看门狗复位)"));
        assert_eq!(reason("STM32H7A3ZI", 0x5802_4530, 1 << 22).as_deref(), Some("PIN (NRST 引脚复位)"));
        // H5 没有单独的上电标志。
        assert!(reason("STM32H563ZI", 0x4402_0CF4, (1 << 27) | (1 << 26)).unwrap().contains("上电或欠压"));
        assert!(reason("STM32H563ZI", 0x4402_0CF4, 0).unwrap().contains("已清除"));
        assert_eq!(reason("nRF52840_xxAA", 0, 0), None);
        assert_eq!(reason("STM32U385RG", 0x4003_0D14, 1 << 29).as_deref(), Some("IWDG (独立看门狗复位)"));
        assert_eq!(reason("STM32WL33CC", 0x4840_0094, 1 << 29).as_deref(), Some("WDG (看门狗复位)"));
        assert!(reason("GD32L233RC", 0x4002_1024, 1 << 23).unwrap().contains("V12"));
        assert_eq!(reason("STM32N657X0", 0, 0), None, "安全态读不可靠，不猜");
    }

    #[test]
    fn picks_the_most_specific_series() {
        let arch = |d: &str| lookup(Some(d)).arch;
        assert_eq!(arch("STM32H563ZI"), Arch::CortexM("Cortex-M33"));
        assert_eq!(arch("STM32WBA52CG"), Arch::CortexM("Cortex-M33"));
        assert_eq!(arch("STM32WB55RG"), Arch::CortexM("Cortex-M4"));
        assert_eq!(arch("ESP32-S3"), Arch::Esp32);
        assert_eq!(arch("GD32VF103CB"), Arch::RiscV);
        assert_eq!(lookup(None).arch, Arch::Unknown);
        assert_eq!(lookup(Some("STM32H7A3ZI")).family(Some("STM32H7A3ZI")), Some("STM32H7A"));
        for (i, s) in SERIES.iter().enumerate() {
            for p in s.prefixes {
                let first = SERIES.iter().position(|o| o.prefixes.iter().any(|q| p.starts_with(q)));
                assert_eq!(first, Some(i), "{p} 被前面的系列挡住");
            }
        }
    }

    #[test]
    fn freezes_watchdogs_without_disturbing_other_bits() {
        let run = |dev: &str, init: &[(u32, u32)]| {
            let mem = RefCell::new(init.iter().copied().collect::<BTreeMap<u32, u32>>());
            let writes = RefCell::new(Vec::new());
            freeze_watchdogs(
                Some(dev),
                &mut |a| Ok(*mem.borrow().get(&a).unwrap_or(&0)),
                &mut |a, v| {
                    writes.borrow_mut().push((a, v));
                    mem.borrow_mut().insert(a, v);
                    Ok(())
                },
            );
            writes.into_inner()
        };
        assert_eq!(run("STM32H563ZI", &[(0x4402_4008, 1)]), [(0x4402_4008, 0x1801)]);
        assert_eq!(run("STM32F407ZG", &[(0xE004_2008, 0x1800)]), [], "已冻结时不重复写");
        assert_eq!(run("STM32G071RB", &[]), [(0x4002_103C, 1 << 27), (0x4001_5808, 0x1800)], "先开调试时钟");
        assert_eq!(run("nRF52840_xxAA", &[]), []);
    }
}
