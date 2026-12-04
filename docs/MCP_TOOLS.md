# ProbeDock MCP 工具参考手册（32 工具）

ProbeDock 通过 `trace-capture.exe --mcp` 对外暴露标准 JSON-RPC 2.0（`protocolVersion: "2025-06-18"`）stdio MCP 服务。当桌面工作台尚未打开时，首次调用工具会自动静默拉起 `127.0.0.1:37651` 后台服务；若桌面端已在运行，AI 工程师与桌面 UI **实时共享同一硬件连接、Epoch 状态与录制日志**。

---

## 客户端接入配置

### TOML 格式（如 Codex）
```toml
[mcp_servers.probedock]
command = 'D:\ProbeDock\trace-capture.exe'
args = ["--mcp"]
```

### JSON 格式（如 Antigravity / Claude Code）
```json
{
  "mcpServers": {
    "probedock": {
      "command": "D:\\ProbeDock\\trace-capture.exe",
      "args": ["--mcp"]
    }
  }
}
```

---

## 典型 AI 硬件在环闭环流程

1. **`get_status`**（可选 `refresh: true`）→ 获取本机探测到的 J-Link DLL、Keil/CMake/CubeCLT 路径、在线 USB 探针与可用 COM 口。
2. **`inspect_project`** → 解析工程文件（`.uvprojx` / `.uvmpw` / `CMakeLists.txt` / `*.csolution.yml` / `*.ewp` / `Cargo.toml`）或 `.elf/.axf`，自动提取芯片型号、构建产物与 `_SEGGER_RTT` 地址。
3. **`connect`** → 建立 `J-Link DLL` / `probe-rs` RTT 直连与/或 `UART COM` 串口采集（支持文本行与 Raw HEX）。
4. **`build_firmware`** + **`flash_and_run`** → 编译并校对 SHA-256 烧录（同固件跳过擦写直接复位），自动递增 **Epoch** 并重新挂载 RTT。
5. **`send_input`** + **`expect_logs`** / **`wait_for_log`** → 下发交互命令并等待有序期望日志序列；若命中 `fail_patterns`（如 `HardFault` / `ASSERT`）立即失败返回，超时时默认自动采样一次 CPU 现场。
6. **`diagnose_target`** / **`read_peripheral`** / **`read_variable`** → 读取 Cortex-M 核心寄存器、Fault 状态字、栈帧反解、SVD 外设寄存器位域或全局变量符号，定位根因后修改代码进入下一轮验证。

---

## 工具列表总览

### 一、环境与工程探测（2 个）
| 工具名 | 作用 | 主要参数 |
| :--- | :--- | :--- |
| `get_status` | 获取服务状态、环境探测（J-Link/Keil/CubeCLT/CMake/GCC/Cargo）、在线探针、串口、RTT 通道与 Epoch | `auto_start`, `refresh` |
| `inspect_project` | 解析工程工作区或 `.elf/.axf` 固件，提取构建目标、设备名与 RTT 符号地址 | `path`*, `toolchain` |

### 二、连接与硬件控制（6 个）
| 工具名 | 作用 | 主要参数 |
| :--- | :--- | :--- |
| `connect` | 连接或重配置 J-Link/probe-rs RTT（直连或 Telnet 19021）及 UART COM 串口 | `rtt_mode`, `probe_backend`, `probe_id`, `device`, `serial_number`, `interface`, `speed_khz`, `rtt_address`, `uart_port`, `uart_baud`, `rtt_framing`, `uart_framing` 等 |
| `disconnect` | 断开并释放全部 J-Link/probe-rs 与串口句柄 | 无 |
| `target_control` | 复位、暂停、恢复运行芯片，或通过 UART RTS 脉冲复位 | `action`* (`reset` / `reset_halt` / `halt` / `go` / `uart_rts_reset`), `reset_mode`, `ms` |
| `target_power` | 控制 J-Link Pin-19 5V 目标供电或配置外部断电重启命令 | `action`* (`on` / `off` / `cycle`) |
| `swo_control` | 开启/关闭 Cortex-M SWO/ITM Trace 并写入 `SWO` 日志流 | `action`* (`start` / `stop`), `cpu_freq_hz`, `swo_freq_hz`, `port_mask` |
| `set_framing` | 在线动态切换 RTT 与/或 UART 为 UTF-8 文本行或 Raw HEX 帧 | `rtt_framing`, `uart_framing` (`line` / `raw`) |

### 三、编译与烧录（2 个）
| 工具名 | 作用 | 主要参数 |
| :--- | :--- | :--- |
| `build_firmware` | 执行固件编译（Keil / CMake / cbuild / IAR / Cargo / custom），返回结构化错误/警告与内存增量 | `project_path`, `toolchain`, `target_name`, `uv4_path`, `custom_build_cmd`, `rebuild`, `timeout_secs` |
| `flash_and_run` | 烧录 `.hex/.axf/.elf/.bin`，自动解析 RTT 地址、清理旧魔数并等待 Bootloader 跳转初始化后挂载 RTT，推进 Epoch | `firmware_path`, `elf_path`, `map_path`, `base_addr`, `rtt_address`, `device`, `probe_backend`, `force` 等 |

### 四、日志交互、断言与会话管理（10 个）
| 工具名 | 作用 | 主要参数 |
| :--- | :--- | :--- |
| `send_input` | 向 RTT Down 通道或 UART TX 发送文本或 HEX 字节流（写入带 `direction: "tx"` 的交互日志） | `target`* (`rtt` / `uart`), `channel`, `text`, `hex`, `line_ending` |
| `read_logs` | 按游标正序或尾部读取日志。超出 4000 行内存环时自动回读 JSONL，`compact=1` 带 `[#id UART TX]` 或 `RX` 标签。将 `session` 随游标提交，跨会话时从新会话首条开始。 | `after`, `session`, `limit`, `tail`, `epoch`, `source`, `channel`, `contains`, `raw`, `compact` |
| `wait_for_log` | 阻塞等待新日志匹配字符串或正则，超时返回最近日志 | `pattern`*, `regex`, `after`, `source`, `epoch`, `timeout_ms` |
| `expect_logs` | HIL 时序断言：按序等待期望模式（`source="UART"/"RTT"` 仅匹配设备 `RX` 行不误触上位机 `TX` 回显），命中 `fail_patterns` 立刻中止，超时自动抓死机现场 | `pattern`, `patterns`, `fail_patterns`, `regex`, `after`, `source`, `epoch`, `timeout_ms`, `on_timeout_diagnose` |
| `summarize_logs` | 归一聚类高频重复日志模板，统计报错/警告条数，节省上下文 Token | `epoch`, `source`, `limit` |
| `compare_epochs` | 对比两个 Epoch 间的日志模板新增/消退与数量变化（适合改代码前后回归） | `epoch_a`*, `epoch_b`*, `source` |
| `snapshot` | 一次聚合当前连接状态、最新日志摘要、Flash/RAM 统计与在线诊断结论 | `tail` |
| `mark_session` | 在日志中手动插入新 Epoch 分隔标记，或切换到全新 `.jsonl` 录制文件 | `tag`, `new_session` |
| `list_sessions` | 列出recordings 目录中的历史 `.jsonl` 会话录制文件 | 无 |
| `read_session_file` | 分页检索历史录制。后续请求将返回的 `next_offset` 作为 `offset`，值为 `null` 时停止。 | `file`*, `offset`, `limit`, `source`, `contains` |

### 五、内存、符号、SVD 与硬件调试（12 个）
| 工具名 | 作用 | 主要参数 |
| :--- | :--- | :--- |
| `diagnose_target` | 读取内核状态（PC/LR/SP/MSP/PSP/xPSR）、Fault 寄存器或 M0+ 压栈现场、复位原因与 ELF 符号化位置 | `elf_path` |
| `list_symbols` | 搜索活跃或指定 `.elf/.axf` 中的函数与数据符号地址 | `filter`, `kind` (`all` / `func` / `data`), `limit`, `elf_path` |
| `read_memory` | 按地址或 ELF 符号名读取目标 RAM/Flash/外设原始字节 | `address`, `symbol`, `size`, `width` (`0`/`1`/`2`/`4`) |
| `write_memory` | 按地址或 ELF 符号名向目标写入十六进制字节 | `address`, `symbol`, `hex`*, `width` |
| `read_variable` | 按符号自动结合尺寸读取全局/静态 C 变量实时数值 | `name`*, `type`, `size` |
| `write_variable` | 按符号在线修改目标 RAM 中全局/静态变量数值 | `name`*, `type`, `value`* |
| `list_peripherals` | 列出自动发现或指定的 CMSIS-SVD 文件中全部外设与基地址 | `svd_path`, `filter` |
| `read_peripheral` | 在线读取指定外设/单个寄存器并解码全部 SVD 位域 | `peripheral`*, `register`, `svd_path` |
| `debug_breakpoint` | 设置、清除或列出硬件/Flash 断点（支持地址或函数符号名） | `action`* (`set` / `clear` / `list`), `symbol`, `address`, `handle` |
| `debug_watchpoint` | 设置、清除或列出 Cortex-M DWT 硬件数据观察点 | `action`* (`set` / `clear` / `list`), `symbol`, `address`, `access` (`read` / `write` / `rw`), `size`, `slot` |
| `debug_step` | 单步执行一条 CPU 指令并返回符号化后的 PC 位置 | 无 |
| `wait_for_halt` | 等待目标 CPU 命中断点/观察点进入 Halt 状态 | `timeout_ms` |

> 注：标注 `*` 的参数为必填项。
