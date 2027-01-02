//! 乐鑫芯片停下后的现场解读：异常原因与 Xtensa 调用栈。只做计算，不接触硬件。
//! 原因表与回溯方法取自 ESP-IDF 的 panic 处理代码。

use crate::jlink::ReadWord;

/// 乐鑫自带 USB 调试口（USB-Serial-JTAG）的 VID / PID。
pub const BUILTIN_USB: (u16, u16) = (0x303A, 0x1001);

/// 能用调试器调试的型号（IDF 目标名），与 probe-rs-espressif 收录的一致。
pub const DEBUGGABLE: &[&str] = &[
    "esp32", "esp32s2", "esp32s3", "esp32s31", "esp32c2", "esp32c3", "esp32c5", "esp32c6", "esp32c61", "esp32h2",
    "esp32p4",
];

/// 芯片没有自带的 USB 调试口，必须外接 JTAG 调试器。
pub fn needs_external_jtag(target: &str) -> bool {
    matches!(target, "esp32" | "esp32s2" | "esp32c2")
}

pub fn is_xtensa(target: &str) -> bool {
    matches!(target, "esp32" | "esp32s2" | "esp32s3")
}

/// EXCCAUSE 中表示程序出错的取值。中断、窗口溢出等正常原因不在其中。
pub fn xtensa_fault(cause: u32) -> Option<&'static str> {
    Some(match cause {
        0 => "IllegalInstruction (非法指令，abort / assert 也会走到这里)",
        2 => "InstructionFetchError (取指失败，多为跳到了无效地址)",
        3 => "LoadStoreError (对该存储区用了不允许的访问宽度)",
        6 => "IntegerDivideByZero (整数除以零)",
        7 => "PCValue (下一条指令地址无效)",
        8 => "Privileged (越权执行特权指令)",
        9 => "LoadStoreAlignment (访问地址未对齐)",
        12 => "InstrPDAddrError (取指总线地址错误)",
        13 => "LoadStorePIFDataError (读写总线数据错误)",
        14 => "InstrPIFAddrError (取指总线地址错误)",
        15 => "LoadStorePIFAddrError (读写总线地址错误)",
        20 => "InstrFetchProhibited (执行了不可执行的地址，多为函数指针损坏)",
        28 => "LoadProhibited (读取了非法地址，多为空指针或野指针)",
        29 => "StoreProhibited (写入了非法地址，多为空指针或野指针)",
        32..=39 => "CoprocessorDisabled (协处理器未启用，多为在中断里用了浮点)",
        _ => return None,
    })
}

/// mcause 中表示程序出错的取值；最高位为 1 是中断。
pub fn riscv_fault(cause: u32) -> Option<&'static str> {
    Some(match cause {
        0 => "Instruction address misaligned (指令地址未对齐)",
        1 => "Instruction access fault (执行了不可执行的地址，多为函数指针损坏)",
        2 => "Illegal instruction (非法指令，abort / assert 也会走到这里)",
        4 => "Load address misaligned (读取地址未对齐)",
        5 => "Load access fault (读取了非法地址，多为空指针或野指针)",
        6 => "Store address misaligned (写入地址未对齐)",
        7 => "Store access fault (写入了非法地址，多为空指针或野指针)",
        12 => "Instruction page fault (取指缺页)",
        13 => "Load page fault (读取缺页)",
        15 => "Store page fault (写入缺页)",
        _ => return None,
    })
}

/// 访问类错误才有对应的出错数据地址。
pub fn has_fault_address(xtensa: bool, cause: u32) -> bool {
    if xtensa {
        matches!(cause, 3 | 9 | 13 | 15 | 28 | 29)
    } else {
        matches!(cause, 4..=7 | 13 | 15)
    }
}

/// 栈上的返回地址高两位存放窗口大小，需换回代码区；减 3 得到调用指令本身。
fn call_site(ret: u32) -> u32 {
    ((ret & 0x3FFF_FFFF) | 0x4000_0000).wrapping_sub(3)
}

fn sane_sp(sp: u32) -> bool {
    (0x3C00_0000..0x4000_0000).contains(&sp) && sp & 0xF == 0
}

/// 停下时的 Xtensa 寄存器。窗口寄存器须已写回栈上。
pub struct XtensaFrame {
    pub pc: u32,
    /// a0–a15
    pub a: [u32; 16],
    pub ps: u32,
}

/// 从当前位置向外的各级代码地址：第一个是 PC，其余是各级调用指令的地址。
pub fn xtensa_backtrace(f: &XtensaFrame, read: ReadWord<'_>) -> Vec<u32> {
    const MAX_DEPTH: usize = 24;
    let mut out = vec![f.pc];
    let (mut next, mut sp) = (f.a[0], f.a[1]);
    // 停在函数第一条指令（entry）时寄存器窗口还没切换，返回地址在 a4 / a8 / a12；
    // 按函数名下的断点都停在这里，不处理就会漏掉直接调用者。
    let callinc = (f.ps >> 16) & 3;
    let at_entry = read(f.pc & !3).is_ok_and(|w| (w >> ((f.pc & 3) * 8)) & 0xFF == 0x36);
    if at_entry && callinc != 0 {
        out.push(call_site(f.a[callinc as usize * 4]));
    }
    while out.len() < MAX_DEPTH && next != 0 && sane_sp(sp) {
        let site = call_site(next);
        if !(0x4000_0000..0x4400_0000).contains(&site) {
            break;
        }
        out.push(site);
        // 上一级的 a0 / a1 保存在本级栈底之下。
        let (Ok(ra), Ok(up)) = (read(sp - 16), read(sp - 12)) else { break };
        if up <= sp {
            break;
        }
        (next, sp) = (ra, up);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn walk(f: &XtensaFrame, mem: &[(u32, u32)]) -> Vec<u32> {
        let mem: BTreeMap<u32, u32> = mem.iter().copied().collect();
        xtensa_backtrace(f, &mut |a| mem.get(&a).copied().ok_or_else(|| "不可读".to_owned()))
    }

    fn frame(pc: u32, ps: u32, regs: &[(usize, u32)]) -> XtensaFrame {
        let mut a = [0; 16];
        for (i, v) in regs {
            a[*i] = *v;
        }
        XtensaFrame { pc, a, ps }
    }

    #[test]
    fn walks_windowed_frames_to_the_task_entry() {
        // draw_icon ← ui_task ← vPortTaskWrapper，返回地址高两位是窗口大小。
        let f = frame(0x4200_A001, 0, &[(0, 0x8200_A103), (1, 0x3FCA_0000)]);
        let mem = [
            (0x3FC9_FFF0, 0x8037_B203),
            (0x3FC9_FFF4, 0x3FCA_0040),
            (0x3FCA_0030, 0),
            (0x3FCA_0034, 0x3FCA_0080),
        ];
        assert_eq!(walk(&f, &mem), [0x4200_A001, 0x4200_A100, 0x4037_B200]);
    }

    #[test]
    fn keeps_the_direct_caller_when_stopped_at_function_entry() {
        // PC 处是 entry，call8 把返回地址放在 a8，a0 仍属于调用者。
        let f = frame(0x4200_A001, 2 << 16, &[(0, 0x8200_C003), (1, 0x3FCA_0000), (8, 0x8200_B003)]);
        let mem = [(0x4200_A000, 0x0041_3600), (0x3FC9_FFF0, 0), (0x3FC9_FFF4, 0x3FCA_0040)];
        assert_eq!(walk(&f, &mem), [0x4200_A001, 0x4200_B000, 0x4200_C000]);
    }

    #[test]
    fn stops_on_corrupt_stacks() {
        let at = |sp| frame(0x4200_A000, 0, &[(0, 0x8200_A103), (1, sp)]);
        assert_eq!(walk(&at(0x1234_5678), &[]).len(), 1, "栈指针无效");
        assert_eq!(walk(&at(0x3FCA_0000), &[]).len(), 2, "读不到上一级");
        // 栈指针不增大说明已损坏，否则会一直绕圈。
        let looped = [(0x3FC9_FFF0, 0x8200_A103), (0x3FC9_FFF4, 0x3FCA_0000)];
        assert_eq!(walk(&at(0x3FCA_0000), &looped).len(), 2);
    }

    #[test]
    fn separates_faults_from_normal_causes() {
        assert!(xtensa_fault(28).unwrap().contains("LoadProhibited"));
        assert_eq!(xtensa_fault(4), None, "中断");
        assert_eq!(xtensa_fault(5), None, "窗口操作");
        assert!(riscv_fault(5).unwrap().contains("Load access fault"));
        assert_eq!(riscv_fault(0x8000_0007), None);
        assert!(has_fault_address(true, 29) && !has_fault_address(true, 0));
    }
}
