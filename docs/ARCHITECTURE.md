# ProbeDock 系统架构与接口说明

## 总体分层设计

```text
+-----------------------------------+        +------------------------------------------+
| Desktop GUI / Browser SPA         |        | AI Client (Codex / Antigravity / Claude) |
| (Tauri 2 WebView2 + React 19 UI)  |        |               JSON-RPC over stdio        |
+-----------------+-----------------+        +--------------------+---------------------+
                  | Tauri IPC / HTTP                              | --mcp
                  v                                               v
        +---------+-----------------------------------------------+---------+
        |            trace-capture.exe (HTTP :37651 + MCP Server)           |
        |  LogStore (RAM 4000 Ring + Disk JSONL) · Epoch Tracker · Builder  |
        +----+----------------------+------------------------+--------------+
             |                      |                        |
             v                      v                        v
   +-------------------+   +------------------+    +--------------------+
   | JLink_x64.dll FFI |   | probe-rs Backend |    | Win32 COM Port     |
   | (SEGGER RTT/SWO)  |   | (STLink/DAP/RV)  |    | (UART Line / HEX)  |
   +-------------------+   +------------------+    +--------------------+
```

---

## 关键模块说明

1. **后端守护进程（`capture/`）**：
   - **`lib.rs`**：单实例 HTTP 服务（默认绑定 `127.0.0.1:37651`）、`LogStore` 内存 4000 行环形缓存 + `.jsonl` 磁盘落盘回溯、Epoch 轮次切换与 15 秒高频重启检测（≥ 4 次告警）；为 `Row` 维护可选 `direction`（`"tx"` / `"rx"`）并在 `compact=1` 输出 `[#id UART TX]` / `[#id RTT#ch RX]` 等方向标签，同时在回放筛选与烧录后 `rtt_address` 持久化上保持同步。
   - **`jlink.rs` / `probe.rs`**：双调试探针引擎。优先通过 `libloading` 动态加载系统探索到的 `JLink_x64.dll`；在 `Flash` / `Reset` 放行前通过 `clear_rtt_magic_if_present` + `wait_rtt_magic_ready` 兼容带 Bootloader 跳转的固件，确保完整识别多通道 RTT 描述符；当未指定或使用通用 CMSIS-DAP / ST-Link / WCH-Link / RISC-V 时路由至 `probe-rs`。
   - **`input.rs`**：Windows 异步/同步混合 COM 口读写管理器（`UartManager::start` 在 600ms 内直报打开失败、`stop` 同步回收 OS 串口句柄）以及 Telnet RTT IAC 过滤与 UTF-8 安全分帧器。
   - **`build.rs` / `keil.rs`**：统一工程识别与构建输出解析器（Keil UV4、CMake File API `codemodel-v2`、CMSIS `cbuild`、IAR `iarbuild`、Rust `Cargo`）。
   - **`elf.rs` / `svd.rs`**：基于 `object` + `addr2line` + `gimli` 的 ELF/AXF 符号和行号提取，以及基于 `svd-parser` 的 CMSIS-SVD 派生外设与寄存器位域解码。
2. **桌面壳（`src-tauri/`）**：
   - [Cargo.toml](../src-tauri/Cargo.toml) 直接定义 `[[bin]] name = "ProbeDock"`；[main.rs](../src-tauri/src/main.rs) 将前端打包产物静态内嵌，通过 `ensure_daemon()` 优先复用同目录 `trace-capture.exe --serve`，找不到时以自身 `--capture --serve` 兜底启动，`read_logs` 支持透传 `limit` 与 `tail`。
   - 为避免重打包兼容性问题，[tauri.conf.json](../src-tauri/tauri.conf.json) 中配置了原生对话框、WebView2 CSP 与 `ProbeDock.html` 资源打包。
3. **前端工作台（`src/`）**：
   - [main.tsx](../src/main.tsx)：顶层连接栏、可折叠动作条、左右悬浮覆盖配置/检查器抽屉、`MemoLogRow` + 虚拟化 `LogStreamPane`（前缀和偏移 + 行高缓存 + `ResizeObserver` 护栏 + 按当前视图剪枝 `filterRows` + 链式非重入轮询 + 首帧 `tail=1000`）、`↗ 发送` / `↙ 接收` 行标记、以及右上角自动消退通知栈。
   - [WaveformDock.tsx](../src/WaveformDock.tsx) & [plotUtils.ts](../src/plotUtils.ts)：Canvas 多通道示波器渲染引擎，支持 `叠加 / 分轨 / 共享Y轴` 三模式、图例悬停高亮、`全显` 一键恢复、平直线防遮挡错开、不可变 `frozenSamples` 暂停快照（跨 `4000` 点环形淘汰依然定格并精确计数）、零分配 `summarizeTelemetrySeries`，以及 `collectChannelPoints` 对窗口外孤立单点的过滤。

---

## 本地 HTTP API 一览（`127.0.0.1:37651`）

写请求使用 `Content-Type: application/json` 和 `Authorization: Bearer <token>`。带 `Origin` 的请求须来自当前回环地址。令牌生成后保存在当前用户的数据目录中，Windows 上为 `%LOCALAPPDATA%\Tracebench\http-token`。桌面端与 MCP 自动读取，浏览器通过 `--browser-url` 获得会话凭据。

实时日志增量读取时，将上次返回的 `session` 随 `after` 一起提交。会话变化时，服务从新会话首条开始读取。历史回放用 `next_offset` 续页，响应受行数和字节数共同限制，`null` 表示已到末页。

### 状态、日志与会话
- `GET /`：返回内置单文件网页版 `ProbeDock.html`
- `GET /api/status`（可选 `?refresh=1`）：返回环境探测、配置、探针、RTT 通道与当前 Epoch
- `GET /api/ports` / `GET /api/probes`：枚举可用串口 / 在线探针
- `GET /api/logs`：按游标读取日志（支持 `after`, `session`, `limit`, `tail`, `epoch`, `source`, `channel`, `contains`, `raw`, `compact`）
- `GET /api/logs/summarize` / `GET /api/logs/compare`：日志模板汇总与跨 Epoch 对比
- `GET /api/wait` / `POST /api/expect` / `POST /api/snapshot`：日志模式等待、序列断言与全局快照
- `GET /api/sessions` / `GET /api/sessions/read` / `POST /api/session/mark`：历史 `.jsonl` 列举、分页回放与插入 Epoch 标记

### 硬件独立控制与编译调试
- `POST /api/jlink/connect` / `POST /api/jlink/disconnect`：单独连接或断开 J-Link / probe-rs 链路
- `POST /api/uart/connect` / `POST /api/uart/disconnect` / `POST /api/uart/lines`：单独打开/关闭串口与控制 DTR/RTS
- `POST /api/connect` / `POST /api/disconnect`：一键全连（一端失败返回 `partial_warning` 不阻断另一端）或全断
- `POST /api/send` / `POST /api/framing`：发送 RTT/UART 数据与在线切换 `line`/`raw` 帧模式
- `GET /api/config` / `POST /api/config`：读取与持久化全局配置
- `POST /api/project/inspect` / `POST /api/build` / `POST /api/flash`：工程解析、编译与 SHA-256 校验烧录
- `POST /api/target/reset` / `halt` / `go` / `diagnose` / `power`：目标运行控制、Fault 现场抓取与 5V 供电
- `POST /api/swo` / `POST /api/mem/read` / `write` / `POST /api/symbols` / `POST /api/var/read` / `write`：SWO、内存及 ELF 变量读写
- `POST /api/svd/peripherals` / `read`：CMSIS-SVD 外设列表与寄存器位域实时解码
- `POST /api/debug/breakpoint` / `watchpoint` / `step` / `wait_halt`：硬件断点、DWT 数据观察点与单步调试

---

## 遥测波形数据协议

`WaveformDock` 自动从非 `SYS` 日志行与 Raw HEX 帧中抽取多通道序列：
1. **键值对（`key=value`）**：例如 `sensor: imu temp=36.4 C · loop=1000 us`、`adc vref=3298 mV vbat=4182 mV`。
2. **VOFA+ FireWater 文本**：例如 `1.5, -2.25, 3300` 或带前缀 `motor: 10.0, 20.5`。
3. **VOFA+ JustFloat 二进制帧**（开启 `Raw HEX` 时）：自动跨分片拼接小端 `float32[]` 并识别帧尾 `00 00 80 7F`。
