use crate::{ensure_daemon_running, http_request};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn tool_ok(val: Value) -> Value {
    json!({
        "content": [{"type": "text", "text": serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string())}]
    })
}

fn tool_err(msg: impl Into<String>) -> Value {
    json!({
        "isError": true,
        "content": [{"type": "text", "text": msg.into()}]
    })
}

fn write_reply(out: &Arc<Mutex<io::Stdout>>, reply: &Value) -> io::Result<()> {
    let mut guard = out.lock().unwrap();
    serde_json::to_writer(&mut *guard, reply)?;
    guard.write_all(b"\n")?;
    guard.flush()
}

pub fn serve() -> io::Result<()> {
    let out = Arc::new(Mutex::new(io::stdout()));
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    for line in io::stdin().lock().lines() {
        workers.retain(|h| !h.is_finished());
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(&line) {
            Ok(msg) => {
                if msg["jsonrpc"] != "2.0" || !msg["method"].is_string() {
                    write_reply(&out, &rpc_error(&msg["id"], -32600, "Invalid request"))?;
                    continue;
                }
                if msg.get("id").is_none() {
                    continue;
                }
                if msg["method"].as_str() == Some("tools/call") {
                    let out_ref = out.clone();
                    workers.push(thread::spawn(move || {
                        if let Some(reply) = dispatch(&msg) {
                            let _ = write_reply(&out_ref, &reply);
                        }
                    }));
                } else if let Some(reply) = dispatch(&msg) {
                    write_reply(&out, &reply)?;
                }
            }
            Err(_) => {
                write_reply(&out, &rpc_error(&Value::Null, -32700, "Parse error"))?;
            }
        }
    }
    for h in workers {
        let _ = h.join();
    }
    Ok(())
}

const INSTRUCTIONS: &str = "ProbeDock builds, flashes and debugs microcontroller firmware on real hardware.\n\
1. Start with get_capabilities: what is possible depends on the chip and the debug probe. Follow its recipes and cautions, and do not retry a feature marked support=no; use the alternative in its note.\n\
2. ESP32 chips are built with ESP-IDF and flashed over the serial port. Start from the serial log: crash backtraces are followed by a SYM line with function and source line. When logs are not enough, connect(attach_debugger=true) enables breakpoints, memory, variables and diagnose_target through the built-in USB port (S3, C3, C5, C6, C61, H2, P4) or an external JTAG probe. While attached, watchdogs are off and a crash halts the chip instead of printing a backtrace and rebooting; detach with attach_debugger=false when done.\n\
3. STM32 / GD32 and other Cortex-M chips go through a debug probe. After a crash run diagnose_target before any reset, otherwise the evidence is lost.\n\
4. On products with several chips pass device_name so that a command cannot reach the wrong chip.\n\
5. Ask the user before anything that erases the whole chip or changes read protection or PRODUCT_STATE.";

/// 多设备产品：给涉及具体芯片的工具统一加上可选的 `device_name`。
fn add_device_name(tools: &mut [Value]) {
    const SWITCH: &str = "Device to work on (see manage_devices). Switches to it first. Omit to use the current device.";
    const CHECK: &str = "Expected device (see manage_devices). The call is refused if the connected link belongs to another device.";
    const FILTER: &str = "Only logs from this device (see manage_devices).";
    for tool in tools {
        let desc = match tool["name"].as_str().unwrap_or_default() {
            "inspect_project" | "connect" | "build_firmware" | "flash_and_run" | "set_framing" => SWITCH,
            "target_control" | "send_input" | "diagnose_target" | "read_memory" | "write_memory" | "list_symbols"
            | "read_variable" | "write_variable" | "list_peripherals" | "read_peripheral" | "debug_breakpoint"
            | "debug_watchpoint" | "debug_step" | "wait_for_halt" | "swo_control" | "target_power" => CHECK,
            "read_logs" | "wait_for_log" | "expect_logs" | "summarize_logs" | "compare_epochs" => FILTER,
            _ => continue,
        };
        tool["inputSchema"]["properties"]["device_name"] = json!({"type": "string", "description": desc});
    }
}

fn tools_schema() -> Value {
    let mut tools: Vec<Value> = Vec::new();
    let part1 = json!([
            {
                "name": "get_status",
                "description": "Get ProbeDock daemon status, auto-discovered J-Link DLL & Keil UV4.exe paths, connected J-Link probes, Windows COM ports, active RTT Up/Down channels, current session and epoch.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "auto_start": {"type": "boolean", "description": "Start background daemon automatically if not running (default true)."},
                        "refresh": {"type": "boolean", "description": "Force re-scan of USB J-Link probes, serial ports, and toolchain paths (default false)."}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "inspect_project",
                "description": "Inspect Keil (.uvprojx/.uvmpw), CMake (CMakeLists.txt), ESP-IDF (ESP32 family), CMSIS-Toolbox (*.csolution.yml), IAR (*.ewp/*.eww), Rust (Cargo.toml) projects or an .elf/.axf firmware file.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Path to project file, directory, or .axf/.elf binary."},
                        "toolchain": {"type": "string", "enum": ["auto", "keil", "keil_uvmpw", "cmake", "esp_idf", "cbuild", "iar", "cargo", "custom"]}
                    },
                    "required": ["path"],
                    "additionalProperties": false
                }
            },
            {
                "name": "get_capabilities",
                "description": "What works and what does not on each chip of the current setup, with the recommended way to reach common goals (verify a change, find a crash, explain a reboot loop, inspect state, multi-chip communication). Takes the chip family, debug probe, project and live connections into account: e.g. ESP32 is observed through serial logs with automatic source-line decoding and can be attached over JTAG on demand, while SWO needs a J-Link. Call this before choosing a debugging approach and after switching chip or probe. `support` is yes / limited / no; when it is no, `note` names the alternative. Also lists cautions that must be respected.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "device_name": {"type": "string", "description": "Only this device (see manage_devices). Omit for all devices."}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "manage_devices",
                "description": "Manage the chips of a multi-MCU product (e.g. an ESP32-S3 plus an STM32 on one board). Each device keeps its own project, chip, probe and serial settings. One probe link and one UART link can be open at the same time and may belong to different devices. Other tools accept device_name: connect/build/flash switch to that device first; memory, variable, debug and reset tools refuse to run if the link belongs to another device.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": ["list", "add", "switch", "rename", "remove"]},
                        "name": {"type": "string", "description": "Device name (1-20 characters)."},
                        "new_name": {"type": "string", "description": "New name for rename."},
                        "current_name": {"type": "string", "description": "When adding the first extra device: the name to give the existing settings."}
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }
            },
            {
                "name": "connect",
                "description": "Connect or reconfigure J-Link DLL / probe-rs (ST-Link, CMSIS-DAP, RISC-V, ESP32 USB-JTAG) direct RTT (or Telnet 19021 fallback) and/or UART COM port without restarting the daemon.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "rtt_mode": {"type": "string", "enum": ["direct", "telnet", "off"]},
                        "attach_debugger": {"type": "boolean", "description": "ESP32 only. connect normally opens just the serial log; true also attaches the JTAG debugger (built-in USB port or external JTAG probe) for breakpoints, memory, variables and diagnose_target, false detaches it. Omit to leave it as is. Takes the single debug-probe link away from another chip."},
                        "probe_backend": {"type": "string", "enum": ["auto", "jlink_dll", "probe_rs"], "description": "Debug probe backend: auto (J-Link DLL first, fallback probe-rs), jlink_dll, or probe_rs."},
                        "probe_id": {"type": "string", "description": "Optional probe selector (e.g. 'jlink:601012345' or '0483:374B:SERIAL')."},
                        "rtt_framing": {"type": "string", "enum": ["line", "raw"], "description": "RTT log framing mode: UTF-8 lines or raw HEX byte frames."},
                        "uart_framing": {"type": "string", "enum": ["line", "raw"], "description": "UART framing mode: UTF-8 lines or raw HEX byte frames."},
                        "device": {"type": "string", "description": "Target MCU device name (e.g. STM32F407ZG, STM32F030C8)."},
                        "serial_number": {"type": "integer", "minimum": 1, "description": "Optional J-Link USB serial number when multiple probes are attached."},
                        "interface": {"type": "string", "enum": ["SWD", "JTAG"]},
                        "speed_khz": {"type": "integer", "minimum": 5, "maximum": 50000},
                        "rtt_address": {"type": "string", "description": "Optional explicit _SEGGER_RTT RAM address (e.g. 0x20000400), used for this connection only."},
                        "rtt_telnet_port": {"type": "integer", "minimum": 1, "maximum": 65535},
                        "jlink_dir": {"type": "string", "description": "Optional directory containing JLink_x64.dll."},
                        "uart_port": {"type": "string", "description": "Windows COM port name (e.g. COM3)."},
                        "uart_baud": {"type": "integer", "minimum": 110},
                        "uart_data_bits": {"type": "integer", "enum": [7, 8]},
                        "uart_parity": {"type": "string", "enum": ["N", "E", "O"]},
                        "uart_stop_bits": {"type": "integer", "enum": [1, 2]},
                        "uart_dtr": {"type": "boolean", "description": "Assert DTR line on serial port open (default true)."},
                        "uart_rts": {"type": "boolean", "description": "Assert RTS line on serial port open (default false)."},
                        "uart_flow_control": {"type": "string", "enum": ["none", "rtscts"], "description": "UART flow control mode."}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "disconnect",
                "description": "Disconnect active probe RTT and UART connections cleanly to release hardware handles.",
                "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
            },
            {
                "name": "build_firmware",
                "description": "Build Keil (.uvprojx/.uvmpw), CMake/Ninja, ESP-IDF (idf.py, environment located automatically), CMSIS-Toolbox cbuild, IAR iarbuild, Rust Cargo, or custom command firmware, returning structured errors/warnings and ELF/HEX/MAP paths. If the build succeeds but the output cannot be determined uniquely, firmware_path is null and artifact_note explains what to specify.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "project_path": {"type": "string", "description": "Path to project file or directory (uses saved project_path if omitted)."},
                        "toolchain": {"type": "string", "enum": ["auto", "keil", "keil_uvmpw", "cmake", "esp_idf", "cbuild", "iar", "cargo", "custom"]},
                        "target_name": {"type": "string", "description": "Optional target / CMake preset / Cargo profile / IAR config name. For CMake with several executables use 'preset::target' (or just the executable target name)."},
                        "uv4_path": {"type": "string", "description": "Optional custom UV4.exe path."},
                        "custom_build_cmd": {"type": "string", "description": "Optional shell build command for toolchain='custom'."},
                        "rebuild": {"type": "boolean", "description": "Full clean rebuild instead of incremental build."},
                        "timeout_secs": {"type": "integer", "minimum": 10, "maximum": 1800, "description": "Default 120; 1800 for ESP-IDF, whose first build compiles the whole SDK."}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "flash_and_run",
                "description": "Flash firmware (.hex/.axf/.elf/.bin) via J-Link DLL or probe-rs (ESP-IDF projects: over the serial port with esptool, writing bootloader, partition table, app and data partitions from the last build; the UART log is released and reopened automatically), resolve _SEGGER_RTT address automatically, mark a new log epoch, reset & run, and attach RTT. Reconnects if the requested probe/device/interface differs from the active connection; refuses to flash stale output after a failed build; skips erase/program only when flash readback matches the same file. Large firmware may take minutes; progress is in get_status.job.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "firmware_path": {"type": "string", "description": "Optional path to .hex/.axf/.elf/.bin (auto-uses active project output if omitted)."},
                        "elf_path": {"type": "string", "description": "Optional .axf/.elf path for _SEGGER_RTT & crash symbols."},
                        "map_path": {"type": "string"},
                        "base_addr": {"type": "string", "description": "Base flash address for .bin files (default 0x08000000)."},
                        "rtt_address": {"type": "string", "description": "Optional explicit _SEGGER_RTT address."},
                        "project_path": {"type": "string"},
                        "target_name": {"type": "string"},
                        "device": {"type": "string"},
                        "probe_backend": {"type": "string", "enum": ["auto", "jlink_dll", "probe_rs"]},
                        "probe_id": {"type": "string"},
                        "serial_number": {"type": "integer", "minimum": 1},
                        "interface": {"type": "string", "enum": ["SWD", "JTAG"]},
                        "speed_khz": {"type": "integer", "minimum": 5, "maximum": 50000},
                        "jlink_dir": {"type": "string"},
                        "app_only": {"type": "boolean", "description": "ESP-IDF only: write just the application (faster). Use a full flash after changing the partition table, bootloader or data partitions."},
                        "uart_port": {"type": "string", "description": "ESP-IDF only: COM port to flash through (default: the device's configured port)."},
                        "flash_baud": {"type": "integer", "minimum": 9600, "maximum": 4000000, "description": "ESP-IDF only: flashing baud rate."},
                        "force": {"type": "boolean", "description": "Force erase/program even if the target already contains this firmware."},
                        "unlock_protection": {"type": "boolean", "description": "STM32/GD32: if the chip is read-protected (RDP Level 1 / GD32 low protection), remove protection first. THIS MASS-ERASES THE WHOLE CHIP, including stored user data. Defaults to the saved setting; ask the user before enabling."},
                        "lock_after": {"type": "boolean", "description": "STM32/GD32: set read protection Level 1 after programming and readback verification (never Level 2). The probe is then disconnected, the target needs a power cycle to run, and RTT/diagnosis stop working until unlocked. Defaults to the saved setting."}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "target_control",
                "description": "Reset, halt, or resume the connected target CPU via J-Link (or pulse UART RTS reset).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": ["reset", "reset_halt", "halt", "go", "uart_rts_reset"]},
                        "reset_mode": {"type": "string", "enum": ["normal", "core", "pin"], "description": "Optional reset method for reset / reset_halt. core and pin are J-Link only."},
                        "ms": {"type": "integer", "minimum": 10, "maximum": 1000}
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }
            },
            {
                "name": "send_input",
                "description": "Send text or hex bytes to RTT down channel or UART TX.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "target": {"type": "string", "enum": ["rtt", "uart"]},
                        "channel": {"type": "integer", "minimum": 0, "description": "RTT down channel index (default 0)."},
                        "text": {"type": "string", "description": "UTF-8 text to send."},
                        "hex": {"type": "string", "description": "Hex bytes to send (e.g. 'AA 55 0D 0A'). Mutually exclusive with text."},
                        "line_ending": {"type": "string", "enum": ["none", "lf", "crlf", "cr"], "description": "Optional line ending appended to text."}
                    },
                    "required": ["target"],
                    "additionalProperties": false
                }
            },
            {
                "name": "read_logs",
                "description": "Read captured logs oldest first. Automatically reads from disk JSONL if after predates the 4000-row RAM buffer. Compare session and epoch to detect resets/flashes.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "after": {"type": "integer", "minimum": 0},
                        "session": {"type": "string", "description": "Session returned with the last cursor; if it changed, the read starts at the new session's first row."},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 1000},
                        "tail": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "Return the newest N matching lines instead of starting forward from after."},
                        "epoch": {"type": "integer", "minimum": 1},
                        "source": {"type": "string", "enum": ["ALL", "RTT", "UART", "SWO", "SYS"]},
                        "channel": {"type": "integer", "minimum": 0},
                        "contains": {"type": "string"},
                        "raw": {"type": "boolean", "description": "Include raw ANSI escape payload if different from clean text (default false)."},
                        "compact": {"type": "boolean", "description": "Also return compact token-saving '[#id SRC] text' lines."}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "wait_for_log",
                "description": "Wait up to timeout_ms for a new log row after cursor matching pattern (substring or regex). By default only output after the latest host action counts; text sent by the host never matches. Returns immediately upon match or returns recent_rows on timeout.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string"},
                        "regex": {"type": "boolean", "description": "Interpret pattern as regex (default false)."},
                        "after": {"type": "integer", "minimum": 0, "description": "Only match rows with id greater than this. Default: rows after the latest host action (send_input, reset, flash, power, connect, mark_session), so output of a previous run never matches. Pass 0 to search the whole session."},
                        "session": {"type": "string", "description": "Session the cursor in after belongs to; if the session has rotated, matching starts at the new session's first row."},
                        "source": {"type": "string", "enum": ["ALL", "RTT", "UART", "SWO", "SYS"]},
                        "epoch": {"type": "integer", "minimum": 1},
                        "timeout_ms": {"type": "integer", "minimum": 50, "maximum": 120000}
                    },
                    "required": ["pattern"],
                    "additionalProperties": false
                }
            },
            {
                "name": "expect_logs",
                "description": "Hardware-in-the-loop log assertion: waits for an ordered sequence of expected patterns, aborts immediately if any fail_pattern occurs (e.g. HardFault/ASSERT), and probes CPU PC/fault state automatically on timeout (this briefly halts the CPU). By default only output after the latest host action counts.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string", "description": "Single expected pattern (if patterns array is omitted)."},
                        "patterns": {"type": "array", "items": {"type": "string"}, "description": "Ordered sequence of expected log patterns."},
                        "fail_patterns": {"type": "array", "items": {"type": "string"}, "description": "Patterns that abort immediately with failed=true (e.g. ['HardFault', 'ERROR'])."},
                        "regex": {"type": "boolean"},
                        "after": {"type": "integer", "minimum": 0, "description": "Only match rows with id greater than this. Default: rows after the latest host action (send_input, reset, flash, power, connect, mark_session), so output of a previous run never matches. Pass 0 to search the whole session."},
                        "session": {"type": "string", "description": "Session the cursor in after belongs to; if the session has rotated, matching starts at the new session's first row."},
                        "source": {"type": "string", "enum": ["ALL", "RTT", "UART", "SWO", "SYS"]},
                        "epoch": {"type": "integer", "minimum": 1},
                        "timeout_ms": {"type": "integer", "minimum": 50, "maximum": 120000},
                        "on_timeout_diagnose": {"type": "boolean", "description": "Sample CPU PC & run fault diagnosis if timed out (default true). Halts the CPU briefly: set false for motor/power targets. Ignored when real-time target protection is enabled in settings."}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "summarize_logs",
                "description": "Deduplicate high-rate repetitive logs into normalized templates with counts, errors, and warnings to save context tokens.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "epoch": {"type": "integer", "minimum": 1},
                        "source": {"type": "string", "enum": ["ALL", "RTT", "UART", "SWO", "SYS"]},
                        "limit": {"type": "integer", "minimum": 10, "maximum": 10000}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "compare_epochs",
                "description": "Diff log templates and counts between two test epochs (e.g. before and after code change).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "epoch_a": {"type": "integer", "minimum": 1},
                        "epoch_b": {"type": "integer", "minimum": 1},
                        "source": {"type": "string", "enum": ["ALL", "RTT", "UART", "SWO", "SYS"]}
                    },
                    "required": ["epoch_a", "epoch_b"],
                    "additionalProperties": false
                }
            }
    ]);
    if let Some(arr) = part1.as_array() {
        tools.extend(arr.iter().cloned());
    }
    let part2 = json!([
            {
                "name": "snapshot",
                "description": "One-shot summary combining daemon status, compact latest logs, Flash/RAM footprint, and CPU diagnosis when connected.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "tail": {"type": "integer", "minimum": 10, "maximum": 200},
                        "diagnose": {"type": "boolean", "description": "Include CPU diagnosis, which briefly halts the target (default true)."}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "diagnose_target",
                "description": "Inspect target halt/fault state, core registers (PC/LR/SP/MSP/PSP/xPSR), ARM Cortex-M fault registers (when available) or Cortex-M0/M0+ stacked exception frame, reset reason, and symbolize addresses via ELF/AXF.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "elf_path": {"type": "string", "description": "Optional .axf/.elf path (uses active Keil project output if omitted)."}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "mark_session",
                "description": "Insert an epoch marker into the log stream or rotate to a brand new JSONL session file.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "tag": {"type": "string"},
                        "new_session": {"type": "boolean"}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "read_memory",
                "description": "Read raw target RAM/Flash/Peripheral memory bytes via J-Link by hex address or ELF symbol.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "address": {"type": "string"},
                        "symbol": {"type": "string"},
                        "size": {"type": "integer", "minimum": 1, "maximum": 16384},
                        "width": {"type": "integer", "enum": [0, 1, 2, 4], "description": "Access bus width in bytes (0=auto, 1/2/4=atomic)."}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "write_memory",
                "description": "Write hex bytes to target RAM or peripheral register via J-Link by hex address or ELF symbol.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "address": {"type": "string"},
                        "symbol": {"type": "string"},
                        "hex": {"type": "string"},
                        "width": {"type": "integer", "enum": [0, 1, 2, 4]}
                    },
                    "required": ["hex"],
                    "additionalProperties": false
                }
            },
            {
                "name": "list_symbols",
                "description": "Search functions and global/static variables in the active or given .elf/.axf firmware.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "filter": {"type": "string"},
                        "kind": {"type": "string", "enum": ["all", "func", "data"]},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 500},
                        "elf_path": {"type": "string"}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "read_variable",
                "description": "Read a global/static C variable live from target RAM using ELF symbol address & size.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "type": {"type": "string", "enum": ["u8", "i8", "u16", "i16", "u32", "i32", "u64", "i64", "f32", "f64", "bytes"]},
                        "size": {"type": "integer", "minimum": 1, "maximum": 256}
                    },
                    "required": ["name"],
                    "additionalProperties": false
                }
            },
            {
                "name": "write_variable",
                "description": "Modify a global/static C variable live in target RAM by exact symbol name. Rejected if the type width differs from the symbol size; use write_memory for struct members or array elements.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": {"type": "string"},
                        "type": {"type": "string", "enum": ["bool", "u8", "i8", "u16", "i16", "u32", "i32", "u64", "i64", "f32", "f64", "hex"], "description": "Inferred from the symbol size if omitted."},
                        "value": {"type": "string"}
                    },
                    "required": ["name", "value"],
                    "additionalProperties": false
                }
            },
            {
                "name": "list_peripherals",
                "description": "List MCU peripherals and base addresses from auto-discovered or specified CMSIS-SVD file.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "svd_path": {"type": "string"},
                        "filter": {"type": "string"}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "read_peripheral",
                "description": "Read MCU peripheral register(s) live via J-Link and decode every SVD bitfield. Reading a whole peripheral skips registers whose read has side effects (DR, FIFO, read-to-clear) and lists them under skipped.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "peripheral": {"type": "string", "description": "Peripheral name (e.g. RCC, USART1, TIM2, GPIOA)."},
                        "register": {"type": "string", "description": "Optional single register name (e.g. CSR, CR1). An explicitly named register is always read."},
                        "include_side_effects": {"type": "boolean", "description": "Also read registers with read side effects (default false)."},
                        "svd_path": {"type": "string"}
                    },
                    "required": ["peripheral"],
                    "additionalProperties": false
                }
            },
            {
                "name": "debug_breakpoint",
                "description": "Set, clear, or list hardware/flash breakpoints by address or ELF symbol name.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": ["set", "clear", "list"]},
                        "symbol": {"type": "string"},
                        "address": {"type": "string"},
                        "handle": {"type": "integer"}
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }
            },
            {
                "name": "debug_watchpoint",
                "description": "Set, clear, or list Cortex-M DWT hardware data watchpoints on memory reads/writes.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": ["set", "clear", "list"]},
                        "symbol": {"type": "string"},
                        "address": {"type": "string"},
                        "access": {"type": "string", "enum": ["read", "write", "rw"]},
                        "size": {"type": "integer", "enum": [1, 2, 4]},
                        "slot": {"type": "integer", "minimum": 0}
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }
            },
            {
                "name": "debug_step",
                "description": "Single-step one CPU instruction and return resolved PC location.",
                "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
            },
            {
                "name": "wait_for_halt",
                "description": "Wait until target CPU halts (e.g. hits breakpoint or DWT watchpoint) up to timeout_ms.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "timeout_ms": {"type": "integer", "minimum": 20, "maximum": 120000}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "swo_control",
                "description": "Enable or disable Cortex-M SWO/ITM stimulus port tracing over SWO pin into 'SWO' log stream (J-Link only).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": ["start", "stop"]},
                        "cpu_freq_hz": {"type": "integer", "minimum": 0},
                        "swo_freq_hz": {"type": "integer", "minimum": 0},
                        "port_mask": {"type": "integer", "minimum": 0}
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }
            },
            {
                "name": "target_power",
                "description": "Control J-Link pin-19 5V target power supply or the configured external power script (receives on/off/cycle via {action} or PROBEDOCK_POWER_ACTION). probe-rs probes need the script.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": ["on", "off", "cycle"]}
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }
            }
    ]);
    if let Some(arr) = part2.as_array() {
        tools.extend(arr.iter().cloned());
    }
    let part3 = json!([
            {
                "name": "set_framing",
                "description": "Live switch RTT and/or UART capture framing between UTF-8 text lines ('line') and raw HEX byte frames ('raw').",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "rtt_framing": {"type": "string", "enum": ["line", "raw"]},
                        "uart_framing": {"type": "string", "enum": ["line", "raw"]}
                    },
                    "additionalProperties": false
                }
            },
            {
                "name": "list_sessions",
                "description": "List saved .jsonl recording session files in the recordings directory for offline inspection or replay.",
                "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
            },
            {
                "name": "read_session_file",
                "description": "Read paginated historical log rows from a saved .jsonl recording file with optional source and text filter.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": {"type": "string", "description": "Filename (e.g. '179610...-1234.jsonl') returned by list_sessions."},
                        "offset": {"type": "integer", "minimum": 0},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 2000},
                        "source": {"type": "string"},
                        "contains": {"type": "string"}
                    },
                    "required": ["file"],
                    "additionalProperties": false
                }
            }
    ]);
    if let Some(arr) = part3.as_array() {
        tools.extend(arr.iter().cloned());
    }
    add_device_name(&mut tools);
    json!({ "tools": tools })
}

fn dispatch(msg: &Value) -> Option<Value> {
    let id = &msg["id"];
    if msg["jsonrpc"] != "2.0" || !msg["method"].is_string() {
        return Some(rpc_error(id, -32600, "Invalid request"));
    }
    if msg.get("id").is_none() {
        return None;
    }
    let result = match msg["method"].as_str()? {
        "initialize" => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "probedock", "version": env!("CARGO_PKG_VERSION")},
            "instructions": INSTRUCTIONS
        }),
        "ping" => json!({}),
        "tools/list" => tools_schema(),
        "tools/call" => {
            let name = msg["params"]["name"].as_str().unwrap_or("");
            let args = msg["params"]
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            if !args.is_object() {
                return Some(rpc_error(id, -32602, "arguments must be an object"));
            }
            call_tool(name, &args)
        }
        _ => return Some(rpc_error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn call_tool(name: &str, args: &Value) -> Value {
    let status_qs = if args.get("refresh").and_then(Value::as_bool) == Some(true) {
        "/api/status?refresh=1"
    } else {
        "/api/status"
    };
    if name == "get_status" && args.get("auto_start").and_then(Value::as_bool) == Some(false) {
        return match http_request("GET", status_qs, None, Duration::from_secs(4)) {
            Ok(v) => tool_ok(v),
            Err(e) => tool_err(format!("Daemon offline: {e}")),
        };
    }
    if let Err(e) = ensure_daemon_running() {
        return tool_err(format!("启动 ProbeDock 后台服务失败: {e}"));
    }

    let outcome = match name {
        "get_status" => http_request("GET", status_qs, None, Duration::from_secs(5)),
        "inspect_project" => http_request("POST", "/api/project/inspect", Some(args), Duration::from_secs(5)),
        "get_capabilities" => {
            let qs = match args.get("device_name").and_then(Value::as_str) {
                Some(d) => format!("/api/capabilities?device={}", percent_encode(d)),
                None => "/api/capabilities".to_owned(),
            };
            http_request("GET", &qs, None, Duration::from_secs(20))
        }
        "manage_devices" => http_request("POST", "/api/devices", Some(args), Duration::from_secs(10)),
        "connect" => http_request("POST", "/api/connect", Some(args), Duration::from_secs(15)),
        "disconnect" => http_request("POST", "/api/disconnect", Some(&json!({})), Duration::from_secs(5)),
        "build_firmware" => {
            let secs = args
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .unwrap_or(1800)
                .clamp(10, 1800);
            http_request("POST", "/api/build", Some(args), Duration::from_secs(secs + 10))
        }
        "flash_and_run" => http_request("POST", "/api/flash", Some(args), Duration::from_secs(660)),
        "target_control" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("");
            let device = args.get("device_name");
            let reset_mode = args.get("reset_mode").and_then(Value::as_str);
            match action {
                "reset" => http_request(
                    "POST",
                    "/api/target/reset",
                    Some(&json!({"mode":"normal","reset_mode":reset_mode,"device_name":device})),
                    Duration::from_secs(10),
                ),
                "reset_halt" => http_request(
                    "POST",
                    "/api/target/reset",
                    Some(&json!({"mode":"halt","reset_mode":reset_mode,"device_name":device})),
                    Duration::from_secs(10),
                ),
                "uart_rts_reset" => http_request(
                    "POST",
                    "/api/target/reset",
                    Some(&json!({"mode":"uart_rts","ms": args.get("ms").and_then(Value::as_u64).unwrap_or(100),"device_name":device})),
                    Duration::from_secs(5),
                ),
                "halt" => http_request("POST", "/api/target/halt", Some(&json!({"device_name":device})), Duration::from_secs(5)),
                "go" => http_request("POST", "/api/target/go", Some(&json!({"device_name":device})), Duration::from_secs(5)),
                _ => return tool_err(format!("Unknown action: {action}")),
            }
        }
        "send_input" => http_request("POST", "/api/send", Some(args), Duration::from_secs(5)),
        "read_logs" => {
            let mut qs = format!(
                "/api/logs?after={}",
                args.get("after").and_then(Value::as_u64).unwrap_or(0)
            );
            if let Some(session) = args.get("session").and_then(Value::as_str) {
                qs.push_str(&format!("&session={}", percent_encode(session)));
            }
            if let Some(lim) = args.get("limit").and_then(Value::as_u64) {
                qs.push_str(&format!("&limit={lim}"));
            }
            if let Some(tail) = args.get("tail").and_then(Value::as_u64) {
                qs.push_str(&format!("&tail={tail}"));
            }
            if let Some(ep) = args.get("epoch").and_then(Value::as_u64) {
                qs.push_str(&format!("&epoch={ep}"));
            }
            if let Some(src) = args.get("source").and_then(Value::as_str) {
                qs.push_str(&format!("&source={}", percent_encode(src)));
            }
            if let Some(ch) = args.get("channel").and_then(Value::as_u64) {
                qs.push_str(&format!("&channel={ch}"));
            }
            if let Some(c) = args.get("contains").and_then(Value::as_str) {
                qs.push_str(&format!("&contains={}", percent_encode(c)));
            }
            if args.get("raw").and_then(Value::as_bool) == Some(true) {
                qs.push_str("&raw=1");
            }
            if args.get("compact").and_then(Value::as_bool) == Some(true) {
                qs.push_str("&compact=1");
            }
            if let Some(d) = args.get("device_name").and_then(Value::as_str) {
                qs.push_str(&format!("&device={}", percent_encode(d)));
            }
            http_request("GET", &qs, None, Duration::from_secs(5))
        }
        "expect_logs" => {
            let mut body = args.clone();
            body["log_device"] = args.get("device_name").cloned().unwrap_or(Value::Null);
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(10_000)
                .clamp(50, 120_000);
            http_request(
                "POST",
                "/api/expect",
                Some(&body),
                Duration::from_millis(timeout_ms + 8000),
            )
        }
        "summarize_logs" => {
            let mut qs = "/api/logs/summarize?".to_owned();
            if let Some(d) = args.get("device_name").and_then(Value::as_str) {
                qs.push_str(&format!("device={}&", percent_encode(d)));
            }
            if let Some(ep) = args.get("epoch").and_then(Value::as_u64) {
                qs.push_str(&format!("epoch={ep}&"));
            }
            if let Some(src) = args.get("source").and_then(Value::as_str) {
                qs.push_str(&format!("source={}&", percent_encode(src)));
            }
            if let Some(lim) = args.get("limit").and_then(Value::as_u64) {
                qs.push_str(&format!("limit={lim}"));
            }
            http_request("GET", &qs, None, Duration::from_secs(10))
        }
        "compare_epochs" => {
            let ea = args.get("epoch_a").and_then(Value::as_u64).unwrap_or(1);
            let eb = args.get("epoch_b").and_then(Value::as_u64).unwrap_or(2);
            let mut qs = format!("/api/logs/compare?epoch_a={ea}&epoch_b={eb}");
            if let Some(src) = args.get("source").and_then(Value::as_str) {
                qs.push_str(&format!("&source={}", percent_encode(src)));
            }
            if let Some(d) = args.get("device_name").and_then(Value::as_str) {
                qs.push_str(&format!("&device={}", percent_encode(d)));
            }
            http_request("GET", &qs, None, Duration::from_secs(10))
        }
        "snapshot" => http_request("POST", "/api/snapshot", Some(args), Duration::from_secs(10)),
        "wait_for_log" => {
            let pattern = args.get("pattern").and_then(Value::as_str).unwrap_or("");
            if pattern.is_empty() {
                return tool_err("pattern is required");
            }
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(10_000)
                .clamp(50, 120_000);
            let mut qs = format!(
                "/api/wait?pattern={}&timeout_ms={timeout_ms}",
                percent_encode(pattern)
            );
            if let Some(after) = args.get("after").and_then(Value::as_u64) {
                qs.push_str(&format!("&after={after}"));
            }
            if let Some(session) = args.get("session").and_then(Value::as_str) {
                qs.push_str(&format!("&session={}", percent_encode(session)));
            }
            if args.get("regex").and_then(Value::as_bool) == Some(true) {
                qs.push_str("&regex=1");
            }
            if let Some(src) = args.get("source").and_then(Value::as_str) {
                qs.push_str(&format!("&source={}", percent_encode(src)));
            }
            if let Some(ep) = args.get("epoch").and_then(Value::as_u64) {
                qs.push_str(&format!("&epoch={ep}"));
            }
            if let Some(d) = args.get("device_name").and_then(Value::as_str) {
                qs.push_str(&format!("&device={}", percent_encode(d)));
            }
            http_request(
                "GET",
                &qs,
                None,
                Duration::from_millis(timeout_ms + 5000),
            )
        }
        "diagnose_target" => http_request("POST", "/api/target/diagnose", Some(args), Duration::from_secs(10)),
        "mark_session" => http_request("POST", "/api/session/mark", Some(args), Duration::from_secs(5)),
        "read_memory" => http_request("POST", "/api/mem/read", Some(args), Duration::from_secs(10)),
        "write_memory" => http_request("POST", "/api/mem/write", Some(args), Duration::from_secs(10)),
        "list_symbols" => http_request("POST", "/api/symbols", Some(args), Duration::from_secs(10)),
        "read_variable" => http_request("POST", "/api/var/read", Some(args), Duration::from_secs(10)),
        "write_variable" => http_request("POST", "/api/var/write", Some(args), Duration::from_secs(10)),
        "list_peripherals" => http_request("POST", "/api/svd/peripherals", Some(args), Duration::from_secs(15)),
        "read_peripheral" => http_request("POST", "/api/svd/read", Some(args), Duration::from_secs(15)),
        "debug_breakpoint" => http_request("POST", "/api/debug/breakpoint", Some(args), Duration::from_secs(10)),
        "debug_watchpoint" => http_request("POST", "/api/debug/watchpoint", Some(args), Duration::from_secs(10)),
        "debug_step" => http_request("POST", "/api/debug/step", Some(args), Duration::from_secs(10)),
        "wait_for_halt" => {
            let ms = args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(10_000).clamp(20, 120_000);
            http_request("POST", "/api/debug/wait_halt", Some(args), Duration::from_millis(ms + 5000))
        }
        "swo_control" => http_request("POST", "/api/swo", Some(args), Duration::from_secs(10)),
        "target_power" => http_request("POST", "/api/target/power", Some(args), Duration::from_secs(60)),
        "set_framing" => http_request("POST", "/api/framing", Some(args), Duration::from_secs(5)),
        "list_sessions" => http_request("GET", "/api/sessions", None, Duration::from_secs(5)),
        "read_session_file" => {
            let file = args.get("file").and_then(Value::as_str).unwrap_or("");
            let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0);
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(400);
            let mut qs = format!(
                "/api/sessions/read?file={}&offset={offset}&limit={limit}",
                percent_encode(file)
            );
            if let Some(src) = args.get("source").and_then(Value::as_str) {
                qs.push_str(&format!("&source={}", percent_encode(src)));
            }
            if let Some(c) = args.get("contains").and_then(Value::as_str) {
                qs.push_str(&format!("&contains={}", percent_encode(c)));
            }
            http_request("GET", &qs, None, Duration::from_secs(10))
        }
        _ => return tool_err(format!("Unknown tool: {name}")),
    };

    match outcome {
        Ok(val) => tool_ok(val),
        Err(e) => tool_err(format!("{e}")),
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_all_closed_loop_tools() {
        let res = dispatch(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).unwrap();
        let tools = res["result"]["tools"].as_array().unwrap();
        let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        for expected in [
            "get_status",
            "inspect_project",
            "get_capabilities",
            "manage_devices",
            "connect",
            "disconnect",
            "build_firmware",
            "flash_and_run",
            "target_control",
            "send_input",
            "read_logs",
            "wait_for_log",
            "expect_logs",
            "summarize_logs",
            "compare_epochs",
            "snapshot",
            "diagnose_target",
            "mark_session",
            "read_memory",
            "write_memory",
            "list_symbols",
            "read_variable",
            "write_variable",
            "list_peripherals",
            "read_peripheral",
            "debug_breakpoint",
            "debug_watchpoint",
            "debug_step",
            "wait_for_halt",
            "swo_control",
            "target_power",
            "set_framing",
            "list_sessions",
            "read_session_file",
        ] {
            assert!(names.contains(&expected), "missing tool {expected}");
        }
        let connect_props = &tools.iter().find(|t| t["name"] == "connect").unwrap()["inputSchema"]["properties"];
        assert!(connect_props.get("uart_dtr").is_some());
        assert!(connect_props.get("uart_rts").is_some());
        assert!(connect_props.get("uart_flow_control").is_some());
        assert!(connect_props.get("probe_backend").is_some());
        assert!(connect_props.get("rtt_framing").is_some());
        assert!(connect_props.get("uart_framing").is_some());
        let read_props = &tools.iter().find(|t| t["name"] == "read_logs").unwrap()["inputSchema"]["properties"];
        assert!(read_props.get("raw").is_some());
        let ctrl_props = &tools.iter().find(|t| t["name"] == "target_control").unwrap()["inputSchema"]["properties"];
        assert!(ctrl_props.get("reset_mode").is_some());
        assert_eq!(tools.len(), 34);
        // 针对具体芯片的工具都能指定设备；与设备无关的不出现该参数。
        let without: Vec<_> = tools
            .iter()
            .filter(|t| t["inputSchema"]["properties"].get("device_name").is_none())
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            without,
            ["get_status", "manage_devices", "disconnect", "snapshot", "mark_session", "list_sessions", "read_session_file"]
        );
    }
}
