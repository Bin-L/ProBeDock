//! 按芯片类型、调试器和当前连接，说明哪些功能能用、不能用时改用什么办法。
//! 清单供 AI（MCP `get_capabilities`）和界面读取，接口层也据此拦截不支持的操作，两边不会说法不一。

use crate::chip::{self, Arch};
use crate::esp_debug;
use crate::probe;
use crate::protection;
use serde::Serialize;
use serde_json::{json, Value};

/// 生成清单所需的现场信息。
#[derive(Clone, Copy, Debug, Default)]
pub struct Facts<'a> {
    pub device: Option<&'a str>,
    /// `jlink_dll` / `probe_rs`；还无法确定时为空串。
    pub backend: &'a str,
    pub esp_idf: bool,
    /// 乐鑫芯片的 IDF 目标名；没有填型号、工程也没选过时为 None。
    pub esp_target: Option<&'a str>,
    pub probe_connected: bool,
    pub uart_connected: bool,
    pub uart_port: Option<&'a str>,
    pub has_elf: bool,
    /// None 表示没有查找。
    pub has_svd: Option<bool>,
    /// probe-rs 内置目标库是否收录该型号；None 表示未知。
    pub probe_rs_target: Option<bool>,
    pub no_auto_halt: bool,
    pub multi_device: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Support {
    Yes,
    Limited,
    No,
}

#[derive(Clone, Debug, Serialize)]
pub struct Feature {
    pub id: &'static str,
    pub support: Support,
    pub tools: &'static [&'static str],
    /// 使用前要先满足的条件：`probe` / `uart` / `elf` / `svd`。
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub needs: &'static [&'static str],
    #[serde(skip_serializing_if = "String::is_empty")]
    pub note: String,
}

const PROBE: &[&str] = &["probe"];
const UART: &[&str] = &["uart"];
const PROBE_ELF: &[&str] = &["probe", "elf"];

fn feature(
    id: &'static str,
    support: Support,
    tools: &'static [&'static str],
    needs: &'static [&'static str],
    note: impl Into<String>,
) -> Feature {
    Feature { id, support, tools, needs, note: note.into() }
}

/// 该乐鑫芯片的 IDF 目标名，取自工程或填写的型号。
fn esp_name(f: &Facts<'_>) -> Option<String> {
    f.esp_target.or(f.device).and_then(crate::espidf::idf_target_name)
}

fn esp_debuggable(f: &Facts<'_>) -> bool {
    // 还不知道具体型号时不拦截，连接时自然会核对。
    probe::can_debug_esp(esp_name(f).as_deref().unwrap_or("esp32s3"))
}

fn jtag_wiring(f: &Facts<'_>) -> &'static str {
    match esp_name(f) {
        Some(t) if esp_debug::needs_external_jtag(&t) => "这个型号没有自带的 USB 调试口，需要外接 JTAG 调试器（如 ESP-Prog）；ST-Link 不能用",
        _ => "用芯片自带的 USB 口即可，不需要另接调试器，同一根线还能看串口日志；probe_backend 与接口设置会自动处理",
    }
}

fn esp32(f: &Facts<'_>) -> Vec<Feature> {
    use Support::*;
    let (build, flash) = if f.esp_idf {
        (
            feature("build", Yes, &["build_firmware"], &[], "ESP-IDF 工程，首次编译需要几分钟"),
            feature(
                "flash",
                Yes,
                &["flash_and_run"],
                &[],
                "经串口烧录，不需要调试器，会自动让出并接回串口。app_only=true 只更新程序；改过分区表、引导程序或资源分区时用默认的全部烧录",
            ),
        )
    } else {
        let note = "还没有设置 ESP-IDF 工程；请把 project_path 指向工程目录（含顶层 CMakeLists.txt）";
        (
            feature("build", Limited, &["build_firmware"], &[], note),
            feature("flash", No, &["flash_and_run"], &[], note),
        )
    };
    let can = esp_debuggable(f);
    let xtensa = esp_name(f).as_deref().is_none_or(esp_debug::is_xtensa);
    // 能用调试器时给出用法，不能时给出替代办法。
    let jtag = |id, tools, needs, how: String, instead: &str| {
        if can {
            feature(id, Yes, tools, needs, how)
        } else {
            feature(id, No, tools, &[], format!("当前版本不能用调试器调试这个型号。{instead}"))
        }
    };
    vec![
        build,
        flash,
        feature(
            "reset",
            Yes,
            &["target_control"],
            if f.probe_connected { PROBE } else { UART },
            "没连调试器时 action=reset 走串口 RTS 线，板子须有自动下载电路或使用芯片自带的 USB 口；连着调试器时由调试器复位，断点会保留",
        ),
        feature("uart_log", Yes, &["read_logs", "wait_for_log", "expect_logs"], UART, "主要的观察手段。用芯片自带 USB 口看日志时，固件须启用 USB Serial/JTAG 控制台"),
        feature("send", Yes, &["send_input"], UART, "target=uart；固件需要自己读取串口命令"),
        feature(
            "crash_log_decode",
            Yes,
            &["read_logs", "expect_logs"],
            &["uart", "elf"],
            "没连调试器时，崩溃后固件会打印 Backtrace 或寄存器，ProbeDock 自动在下一行追加 `SYM:`，给出函数和源码行号。芯片里的固件必须与最近一次编译一致",
        ),
        feature("reset_reason", Yes, &["read_logs"], UART, "看启动日志的 `rst:0x…(原因)` 行，例如 TG0WDT_SYS_RST 是看门狗；也可在固件里打印 esp_reset_reason()"),
        jtag(
            "crash_diagnosis",
            &["diagnose_target"],
            PROBE,
            if xtensa {
                "解码异常原因、出错地址和完整调用栈。连着调试器时程序崩溃会停在出错处，不打印 Backtrace 也不重启，先诊断再复位"
            } else {
                "解码异常原因和出错地址，只给出当前位置和上一级调用者。连着调试器时程序崩溃会停在出错处，不打印寄存器也不重启，先诊断再复位"
            }
            .into(),
            "请看串口日志里的 Backtrace 和随后的 SYM 行",
        ),
        jtag("halt", &["target_control"], PROBE, esp_halt_note(f), "要停在某处，请在代码里加日志或 abort() 让它打印调用栈"),
        jtag(
            "breakpoints",
            &["debug_breakpoint", "debug_step", "wait_for_halt"],
            PROBE,
            "通常只有 2 个硬件断点，用完请清除；双核一起停、一起走。断点会影响无线和界面的实时性".into(),
            "请在关注的位置加 ESP_LOGI，再用 expect_logs 等待",
        ),
        feature("watchpoints", No, &["debug_watchpoint"], &[], "ESP32 不支持数据观察点。排查内存被改写：在 menuconfig 开启堆内存检查或栈溢出检查，或在可疑函数处设断点后 read_variable 比较"),
        jtag(
            "memory",
            &["read_memory", "write_memory"],
            PROBE,
            if xtensa { "读写时会让 CPU 停顿极短时间，不要高频轮询" } else { "不需要暂停程序" }.into(),
            "请在固件里用 ESP_LOG_BUFFER_HEX 打印",
        ),
        jtag("variables", &["read_variable", "write_variable", "list_symbols"], PROBE_ELF, "只能读写全局和静态变量".into(), "请用 ESP_LOGI 打印变量，或做一个串口命令配合 send_input 查询"),
        if !can {
            feature("peripherals", No, &["list_peripherals", "read_peripheral"], &[], "请在固件里读取寄存器并打印")
        } else if f.has_svd == Some(false) {
            feature("peripherals", Limited, &["list_peripherals", "read_peripheral"], &["probe", "svd"], "需要把 svd_path 设为乐鑫官方的 SVD 文件（github.com/espressif/svd）；或按技术参考手册的地址用 read_memory 读取")
        } else {
            feature("peripherals", Yes, &["list_peripherals", "read_peripheral"], &["probe", "svd"], "按寄存器和位域解码；默认跳过读取会改变状态的寄存器")
        },
        feature("rtt_log", No, &["connect"], &[], "请用串口日志"),
        feature("swo", No, &["swo_control"], &[], "该内核没有 SWO 输出，请用串口日志"),
        feature(
            "read_protection",
            No,
            &["flash_and_run"],
            &[],
            "ESP32 用 Secure Boot 和 Flash 加密，写入 eFuse 后不可恢复，ProbeDock 不提供；请按乐鑫官方流程操作",
        ),
    ]
}

fn esp_halt_note(f: &Facts<'_>) -> String {
    let mut note = format!("先用 connect(attach_debugger=true) 接上调试器：{}。连接期间看门狗会被关掉", jtag_wiring(f));
    if f.no_auto_halt {
        note.push_str("。用户已开启实时目标保护，不要主动暂停 CPU，除非用户同意");
    }
    note
}

fn debug_probe(f: &Facts<'_>, arch: Arch) -> Vec<Feature> {
    use Support::*;
    let prs = f.backend == "probe_rs";
    let series = chip::lookup(f.device);
    let core = if let Arch::CortexM(c) = arch { Some(c) } else { None };
    let v6m = matches!(core, Some("Cortex-M0" | "Cortex-M0+"));
    let riscv = arch == Arch::RiscV;

    let mut out = vec![
        feature("build", Yes, &["build_firmware"], &[], ""),
        match (prs, f.probe_rs_target) {
            (true, Some(false)) => feature(
                "flash",
                No,
                &["flash_and_run"],
                PROBE,
                if core.is_some() {
                    "probe-rs 没有收录这个型号的烧录算法。仍可按通用内核连接，断点、内存、变量和死机诊断都能用；烧录请用 J-Link（probe_backend=jlink_dll）或厂商工具"
                } else {
                    "probe-rs 的内置目标库没有这个型号，无法连接和烧录。请核对型号写法，或改用 J-Link（probe_backend=jlink_dll）"
                },
            ),
            _ => feature("flash", Yes, &["flash_and_run"], PROBE, "烧录后自动校验、复位并接上 RTT"),
        },
        feature(
            "reset",
            Yes,
            &["target_control"],
            PROBE,
            if prs { "只支持 normal 方式；core / pin 复位需要 J-Link" } else { "reset_mode 可选 normal / core / pin" },
        ),
        feature("halt", Yes, &["target_control"], PROBE, halt_note(series, f)),
        feature("rtt_log", Yes, &["read_logs", "wait_for_log", "expect_logs"], PROBE, "首选日志方式，几乎不影响运行；固件须集成 SEGGER RTT"),
        feature("uart_log", Yes, &["read_logs", "wait_for_log", "expect_logs"], UART, ""),
        feature("send", Yes, &["send_input"], &[], "target=rtt 或 uart，取决于固件从哪里读命令"),
        feature("memory", Yes, &["read_memory", "write_memory"], PROBE, "运行中也能读，不需要暂停"),
        feature("variables", Yes, &["read_variable", "write_variable", "list_symbols"], PROBE_ELF, "只能读写全局和静态变量"),
        feature("breakpoints", Yes, &["debug_breakpoint", "debug_step", "wait_for_halt"], PROBE, "硬件断点，数量有限，用完请清除"),
    ];
    out.push(if riscv {
        feature("watchpoints", No, &["debug_watchpoint"], &[], "数据观察点只适配了 Cortex-M；请用断点，或反复 read_variable 比较")
    } else {
        let note = if v6m { "该内核通常只有 1–2 个观察点" } else { "找出是谁改写了变量：设观察点后用 wait_for_halt 等待" };
        feature("watchpoints", if v6m { Limited } else { Yes }, &["debug_watchpoint"], PROBE, note)
    });
    out.push(if riscv {
        feature("crash_diagnosis", Limited, &["diagnose_target"], PROBE, "只给出寄存器和当前位置，不解码故障原因；请结合固件打印的 mcause / mepc")
    } else if v6m {
        feature("crash_diagnosis", Yes, &["diagnose_target"], PROBE, "该内核没有故障状态寄存器，靠异常栈帧定位出错位置。先诊断再复位，否则现场会丢")
    } else {
        feature("crash_diagnosis", Yes, &["diagnose_target"], PROBE, "解码故障原因、出错位置和调用栈。先诊断再复位，否则现场会丢")
    });
    out.push(if series.reads_reset_reason() {
        feature(
            "reset_reason",
            Yes,
            &["diagnose_target"],
            PROBE,
            "见返回的 reset_reason。标志会累积到程序清除为止，NRST 常与其他原因同时出现；程序启动时若清除标志则读不到",
        )
    } else {
        feature("reset_reason", No, &["diagnose_target"], &[], "这个系列还没有适配；请在固件启动时读取复位标志并打印")
    });
    out.push(match f.has_svd {
        Some(false) => feature(
            "peripherals",
            Limited,
            &["list_peripherals", "read_peripheral"],
            &["probe", "svd"],
            "本机没有找到这个型号的 SVD 文件，请设置 svd_path；或按参考手册地址用 read_memory 读取",
        ),
        _ => feature("peripherals", Yes, &["list_peripherals", "read_peripheral"], &["probe", "svd"], "按寄存器和位域解码；默认跳过读取会改变状态的寄存器"),
    });
    out.push(if riscv || v6m || core == Some("Cortex-M23") {
        feature("swo", No, &["swo_control"], &[], "该内核没有 SWO 输出；请用 RTT 或串口日志")
    } else if prs {
        feature("swo", No, &["swo_control"], &[], "SWO 仅支持 J-Link；ST-Link / CMSIS-DAP 请用 RTT 或串口日志")
    } else if f.backend.is_empty() {
        feature("swo", Limited, &["swo_control"], PROBE, "只有用 J-Link 时可用，还需要接 SWO 引脚；其他调试器请用 RTT")
    } else {
        feature("swo", Yes, &["swo_control"], PROBE, "需要接 SWO 引脚")
    });
    let device = f.device.unwrap_or_default();
    out.push(match protection::check_supported(device) {
        Ok(()) => feature(
            "read_protection",
            Yes,
            &["flash_and_run"],
            PROBE,
            "unlock_protection 会擦除整片 Flash，必须先征得用户同意；lock_after 之后无法调试，只用于出厂",
        ),
        Err(why) => feature("read_protection", No, &["flash_and_run"], &[], why),
    });
    out
}

fn halt_note(series: &chip::Series, f: &Facts<'_>) -> String {
    let mut note = if series.freezes_watchdog() {
        "暂停期间看门狗会自动冻结".to_owned()
    } else {
        "这个系列没有适配看门狗冻结：暂停过久可能被看门狗复位，调试时请在固件里关闭看门狗".to_owned()
    };
    if f.no_auto_halt {
        note.push_str("。用户已开启实时目标保护，不要主动暂停 CPU，除非用户同意");
    }
    note
}

pub fn features(f: &Facts<'_>) -> Vec<Feature> {
    match chip::lookup(f.device).arch {
        Arch::Esp32 => esp32(f),
        // 没填型号但工程是 ESP-IDF，同样按 ESP32 处理。
        Arch::Unknown if f.esp_idf => esp32(f),
        arch => debug_probe(f, arch),
    }
}

fn is_esp(f: &Facts<'_>) -> bool {
    match chip::lookup(f.device).arch {
        Arch::Esp32 => true,
        Arch::Unknown => f.esp_idf,
        _ => false,
    }
}

/// 目标 → 推荐做法。只列出当前芯片和调试器做得到的。
fn recipes(f: &Facts<'_>) -> Vec<Value> {
    let how = |goal: &str, steps: &str| json!({ "goal": goal, "how": steps });
    let mut out = if is_esp(f) {
        let mut v = vec![
            how("改代码后验证", "build_firmware → flash_and_run（只改程序用 app_only=true）→ expect_logs 等待启动日志，fail_patterns 填 [\"Guru Meditation\", \"was called at PC\"]"),
            how("查死机", "先看日志：read_logs 查找 Guru Meditation 和 SYM 行，SYM 行就是出错的函数和源码行号，多数情况到这里就够了"),
            how("查反复重启", "read_logs 查看每次的 rst:0x…(原因)；看门狗类原因优先检查长时间占用 CPU 的任务和死锁"),
            how("查界面卡顿或内存不足", "让固件定时打印 `fps=… heap=…` 这样的 key=value，用 read_logs 看趋势，界面上可画成波形"),
        ];
        v.extend(if esp_debuggable(f) {
            vec![
                how("查变量或状态", "connect(attach_debugger=true) → read_variable（全局和静态变量），不用改代码；只在本地变量里的值要加 ESP_LOGI 打印"),
                how("查卡死（不崩溃也不打印）", "connect(attach_debugger=true) → diagnose_target 看各级调用者；隔几秒再做一次，位置相同就是卡在那里"),
                how("日志不够、要看崩溃瞬间的数据", "connect(attach_debugger=true) → 复现问题 → 日志出现“固件崩溃”后 diagnose_target、read_variable → 查完 target_control(reset)，最后 connect(attach_debugger=false)"),
            ]
        } else {
            vec![how("查变量或状态", "在代码里加 ESP_LOGI，重新编译烧录后看日志；不能直接读内存")]
        });
        v
    } else {
        let riscv = chip::lookup(f.device).arch == Arch::RiscV;
        let mut v = vec![
            how("改代码后验证", "build_firmware → flash_and_run → expect_logs 等待期望的日志"),
            how("查死机", "不要先复位。diagnose_target 看故障原因和出错位置 → read_variable 看相关变量"),
            how("查反复重启", "diagnose_target 看 reset_reason；是看门狗就检查喂狗位置和长时间关中断的代码"),
            how("查外设不工作", "read_peripheral 看时钟使能、引脚复用和状态寄存器；没有 SVD 时用 read_memory"),
            how("不能停 CPU 的场合（电机、电源）", "只用日志、read_variable 和 read_memory；不要用断点、halt、diagnose_target"),
        ];
        if !riscv {
            v.push(how("查变量被谁改写", "debug_watchpoint(access=write) → wait_for_halt → 看停下的位置；查完清除观察点并 target_control(go)"));
        }
        v
    };
    if f.multi_device {
        out.push(how(
            "两颗芯片通信联调",
            "同一时间只能连一路调试器和一路串口。一颗走调试器 RTT、另一颗走串口，可同时连接。read_logs 不带 device_name，按时间先后对照两边日志；发送命令和等待结果时用 device_name 指明芯片",
        ));
    }
    out
}

fn cautions(f: &Facts<'_>) -> Vec<&'static str> {
    let name = f.device.unwrap_or_default().trim().to_ascii_uppercase();
    let mut out = Vec::new();
    if name.starts_with("STM32H5") {
        out.push("STM32H5 没有 RDP Level 1，用产品状态 (PRODUCT_STATE) 代替。未写入调试认证密码就切到 Closed 会永久失去调试权限，Locked 不可恢复。不要改动产品状态，除非用户明确要求并已备好密码");
    }
    if name.starts_with("STM32H7R") || name.starts_with("STM32H7S") {
        out.push("该系列用产品生命周期状态代替 RDP，误操作可能永久锁死，不要改动");
    }
    if ["STM32H745", "STM32H747", "STM32H755", "STM32H757"].iter().any(|p| name.starts_with(p)) {
        out.push("双核芯片：只调试 Cortex-M7，不能操作 Cortex-M4");
    }
    if !is_esp(f) && chip::lookup(f.device).arch == Arch::Unknown {
        out.push(if name.is_empty() {
            "还没有填写芯片型号，以下按通用 Cortex-M 估计；请先设置 device"
        } else {
            "这个型号不在芯片表中，以下按通用 Cortex-M 估计，实际以操作结果为准"
        });
    }
    if is_esp(f) && esp_debuggable(f) {
        out.push("调试器同一时间只能连一颗芯片：给 ESP32 接上调试口会断开 STM32 的调试器，反之亦然");
        out.push("接着调试口时看门狗是关的，崩溃后也不会自动重启。查看门狗复位、验证自动恢复或长时间运行时，请先 connect(attach_debugger=false) 再复位一次");
    }
    if f.backend.is_empty() && !is_esp(f) {
        out.push("还没有连接调试器，SWO 和复位方式等以连接后的结果为准");
    }
    out
}

fn next_step(f: &Facts<'_>) -> Option<&'static str> {
    if is_esp(f) {
        return match (f.uart_connected, f.uart_port.is_some()) {
            (true, _) => None,
            (false, true) => Some("串口还没打开：connect"),
            (false, false) => Some("还没有选择串口：get_status(refresh=true) 查看串口列表，再用 connect(uart_port=…)"),
        };
    }
    (!f.probe_connected).then_some("调试器还没连接：connect（或直接 flash_and_run，会自动连接）")
}

pub fn family(device: Option<&str>, esp_idf: bool) -> Option<&'static str> {
    let f = Facts { device, esp_idf, ..Default::default() };
    chip::lookup(device).family(device).or(is_esp(&f).then_some("ESP32"))
}

pub fn summary(f: &Facts<'_>) -> Value {
    let s = chip::lookup(f.device);
    let core = match s.arch {
        Arch::CortexM(c) => Some(c),
        Arch::RiscV => Some("RISC-V"),
        _ if is_esp(f) => esp_name(f).map(|t| if esp_debug::is_xtensa(&t) { "Xtensa" } else { "RISC-V" }),
        _ => None,
    };
    json!({
        "chip": f.device,
        "family": family(f.device, f.esp_idf),
        "core": core,
        "debug_path": if !is_esp(f) { "probe" } else if esp_debuggable(f) { "uart+probe" } else { "uart" },
        "probe_backend": (!f.backend.is_empty() && (!is_esp(f) || esp_debuggable(f))).then_some(f.backend),
        "ready": { "probe": f.probe_connected, "uart": f.uart_connected, "elf": f.has_elf },
        "next_step": next_step(f),
        "features": features(f),
        "recipes": recipes(f),
        "cautions": cautions(f),
    })
}

/// 该请求对应的功能在这颗芯片上不可用时，返回原因和替代办法。
pub fn refuse(f: &Facts<'_>, path: &str, mode: Option<&str>) -> Option<String> {
    let id = match path {
        "/api/target/halt" | "/api/target/go" => "halt",
        "/api/target/reset" if mode == Some("halt") => "halt",
        "/api/target/diagnose" => "crash_diagnosis",
        "/api/mem/read" | "/api/mem/write" => "memory",
        "/api/var/read" | "/api/var/write" => "variables",
        "/api/svd/peripherals" | "/api/svd/read" => "peripherals",
        "/api/debug/breakpoint" | "/api/debug/step" | "/api/debug/wait_halt" => "breakpoints",
        "/api/debug/watchpoint" => "watchpoints",
        "/api/swo" => "swo",
        _ => return None,
    };
    let chip = f.device.unwrap_or("ESP32");
    let x = features(f).into_iter().find(|x| x.id == id)?;
    if x.support == Support::No {
        return Some(format!("{chip} 不支持这个操作：{}", x.note));
    }
    // ESP32 平时只开串口，调试器要单独接上；直接报“未连接”看不出该怎么做。
    (is_esp(f) && !f.probe_connected && x.needs.contains(&"probe")).then(|| {
        format!("{chip} 的调试器还没有接上：connect(attach_debugger=true)，或在界面的「调试器」旁点「连接」。{}", jtag_wiring(f))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(f: &Facts<'_>, id: &str) -> Feature {
        features(f).into_iter().find(|x| x.id == id).unwrap_or_else(|| panic!("缺少 {id}"))
    }

    #[test]
    fn esp32_debugs_over_its_builtin_usb_port() {
        let off = Facts { device: Some("ESP32"), esp_target: Some("esp32s3"), esp_idf: true, ..Default::default() };
        let f = Facts { probe_connected: true, ..off };
        let can = probe::can_debug_esp("esp32s3");
        for id in ["breakpoints", "memory", "variables", "crash_diagnosis", "halt"] {
            let want = if can { Support::Yes } else { Support::No };
            assert_eq!(find(&f, id).support, want, "{id}");
        }
        for (path, id) in [("/api/mem/read", "memory"), ("/api/debug/step", "breakpoints")] {
            assert_eq!(refuse(&f, path, None).is_none(), can, "{id}");
        }
        // 做不到的要说明替代办法。
        for p in ["/api/debug/watchpoint", "/api/swo"] {
            assert!(refuse(&f, p, None).is_some_and(|m| m.contains("请") || m.contains("排查")), "{p}");
        }
        assert_eq!(find(&f, "crash_log_decode").support, Support::Yes);
        assert_eq!(find(&off, "reset").needs, UART);
        assert_eq!(refuse(&f, "/api/target/reset", Some("normal")), None);
        // 没填型号、只有 ESP-IDF 工程时也要认出来。
        let bare = Facts { esp_idf: true, ..Default::default() };
        assert_eq!(summary(&bare)["family"], "ESP32");
        if can {
            assert!(refuse(&off, "/api/mem/read", None).unwrap().contains("attach_debugger"), "要说明怎么接上");
            assert_eq!(summary(&f)["core"], "Xtensa");
            assert!(find(&f, "halt").note.contains("自带的 USB 口"));
            let old = Facts { device: Some("ESP32"), ..Default::default() };
            assert!(find(&old, "halt").note.contains("ESP-Prog"), "老型号没有自带调试口");
            let c3 = Facts { device: Some("ESP32-C3"), ..Default::default() };
            assert!(find(&c3, "crash_diagnosis").note.contains("上一级"), "RISC-V 没有完整调用栈");
        }
        let future = Facts { device: Some("ESP32-H99"), ..Default::default() };
        assert!(refuse(&future, "/api/mem/read", None).unwrap().contains("ESP_LOG"));
    }

    #[test]
    fn stm32h563_is_debuggable_but_not_lockable() {
        let f = Facts { device: Some("STM32H563ZI"), backend: "probe_rs", probe_rs_target: Some(true), ..Default::default() };
        for id in ["flash", "breakpoints", "crash_diagnosis", "reset_reason", "watchpoints"] {
            assert_eq!(find(&f, id).support, Support::Yes, "{id}");
        }
        assert_eq!(find(&f, "read_protection").support, Support::No);
        assert!(find(&f, "halt").note.contains("自动冻结"));
        assert!(summary(&f)["cautions"][0].as_str().unwrap().contains("PRODUCT_STATE"));
        // SWO 取决于调试器。
        assert!(refuse(&f, "/api/swo", None).unwrap().contains("J-Link"));
        assert_eq!(refuse(&Facts { backend: "jlink_dll", ..f }, "/api/swo", None), None);
    }

    #[test]
    fn limits_follow_the_core() {
        let m0 = Facts { device: Some("STM32G071RB"), backend: "jlink_dll", ..Default::default() };
        assert!(refuse(&m0, "/api/swo", None).unwrap().contains("RTT"));
        let rv = Facts { device: Some("GD32VF103CB"), ..Default::default() };
        assert!(refuse(&rv, "/api/debug/watchpoint", None).is_some());
        assert_eq!(find(&rv, "crash_diagnosis").support, Support::Limited);
        // 不认识的型号不拦截，只提醒。
        let other = Facts { device: Some("nRF52840_xxAA"), backend: "jlink_dll", ..Default::default() };
        for p in ["/api/mem/read", "/api/debug/watchpoint", "/api/swo", "/api/target/diagnose"] {
            assert_eq!(refuse(&other, p, None), None, "{p}");
        }
        assert!(summary(&other)["cautions"].to_string().contains("不在芯片表中"));
        let missing = Facts { device: Some("STM32F999"), backend: "probe_rs", probe_rs_target: Some(false), ..Default::default() };
        assert_eq!(find(&missing, "flash").support, Support::No);
        let generic = Facts { device: Some("STM32WL33CC"), backend: "probe_rs", probe_rs_target: Some(false), ..Default::default() };
        assert!(find(&generic, "flash").note.contains("仍可按通用内核连接"));
        assert_eq!(find(&generic, "breakpoints").support, Support::Yes);
    }
}
