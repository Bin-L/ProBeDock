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
   - **`lib.rs`**：单实例 HTTP 服务（默认绑定 `127.0.0.1:37651`）、`LogStore` 内存 4000 行环形缓存 + `.jsonl` 磁盘落盘回溯、Epoch 轮次切换与设备自行重启检测（60 秒内合计约 4 次启动即告警，上位机复位不计入）；为 `Row` 维护可选 `direction`（`"tx"` / `"rx"`）并在 `compact=1` 输出 `[#id UART TX]` / `[#id RTT#ch RX]` 等方向标签，并在回放筛选上保持同步。`last_build` 记录最近一次编译的工程、目标与产物，烧录、RTT 定位和符号解析都据此取文件；编译、烧录等硬件任务由任务锁互斥，进度见 `/api/status` 的 `job`。
     - **多设备**：配置顶层字段是当前设备的设置，`devices` 保存各设备档案，切换时互换。探针与串口链路各记录所属设备（`Link::{Probe,Uart}`），入库的 `Row.device` 取自链路归属而非当前设备，因此切换设备不影响已连接链路的标记、符号解析和分帧。请求带 `device_name` 时由 `route_to_device` 统一处理：连接、编译、烧录先切换设备，直接操作硬件的请求核对链路归属。重启检测按设备分开计数。
   - **`jlink.rs` / `probe.rs`**：双调试探针引擎。优先通过 `libloading` 动态加载系统探索到的 `JLink_x64.dll`；在 `Flash` / `Reset` 放行前通过 `clear_rtt_magic_if_present` + `wait_rtt_magic_ready` 兼容带 Bootloader 跳转的固件，确保完整识别多通道 RTT 描述符；当未指定或使用通用 CMSIS-DAP / ST-Link / WCH-Link / RISC-V 时路由至 `probe-rs`。乐鑫芯片由官方插件 `probe-rs-espressif` 支持，只走 `probe-rs`：自动选择芯片自带的 USB 调试口（不会与同板的 ST-Link 混淆），各核一起停、一起走，并代为处理固件经调试口发来的请求；`esp_debug.rs` 解读异常原因和 Xtensa 调用栈。两者共用固件回读校验、DWT 观察点编码（区分 ARMv7-M / ARMv8-M）与 Cortex-M 现场分析，并轮询 `DHCSR.S_RESET_ST` 发现芯片自行复位。
   - **`protection.rs`**：STM32 / GD32 读保护。`prepare` 在擦写前核对芯片 ID、内核与选项字节布局，读取保护级别并按需解除，`lock_after_flash` 回读校验后写入 Level 1；两后端只实现寄存器读写、复位和重连。其余选项位保持原值，任何路径都不写 Level 2。
   - **`chip.rs` / `capability.rs`**：`chip.rs` 是各系列的差异表（内核、复位标志寄存器、看门狗冻结寄存器），两种后端共用；没有核对过资料的系列留空，只影响这几项，不影响烧录和调试。`capability.rs` 结合芯片、后端、工程和连接生成功能清单，`get_capabilities` 与接口拦截使用同一份数据。新增芯片系列时改这两处。
   - **`firmware.rs` / `progress.rs`**：HEX/ELF/BIN 段解析，以及编译、烧录的任务进度。
   - **`input.rs`**：Windows 异步/同步混合 COM 口读写管理器（`UartManager::start` 在 600ms 内直报打开失败、`stop` 同步回收 OS 串口句柄）以及 Telnet RTT IAC 过滤与 UTF-8 安全分帧器。
   - **`build.rs` / `keil.rs`**：统一工程识别与构建输出解析器（Keil UV4、CMake File API `codemodel-v2`、CMSIS `cbuild`、IAR `iarbuild`、Rust `Cargo`）。
   - **`espidf.rs`**：查找 ESP-IDF（手动指定 → 上次编译所用 → `IDF_PATH` → 安装器登记文件），用 `idf_tools.py export` 取得环境后调用 `idf.py build`。烧录内容取自编译生成的 `flasher_args.json`，只接受白名单内的参数，启用 Flash 加密时拒绝；烧录前释放串口，结束后接回。
   - **`elf.rs` / `svd.rs`**：基于 `object` + `addr2line` + `gimli` 的 ELF/AXF 符号和行号提取，以及基于 `svd-parser` 的 CMSIS-SVD 派生外设与寄存器位域解码。
2. **桌面壳（`src-tauri/`）**：
   - [Cargo.toml](../src-tauri/Cargo.toml) 直接定义 `[[bin]] name = "ProbeDock"`；[main.rs](../src-tauri/src/main.rs) 将前端打包产物静态内嵌，通过 `ensure_daemon()` 优先复用同目录 `trace-capture.exe --serve`，找不到时以自身 `--capture --serve` 兜底启动，`read_logs` 支持透传 `limit` 与 `tail`。
   - **在线更新**：[update.rs](../src-tauri/src/update.rs) 提供界面命令，[capture/src/update.rs](../capture/src/update.rs) 读取 `https://update.orivo.top/probedock/manifest.json` 与同名 `.sig`，用内置公钥验证 Ed25519 签名后分段下载并核对 SHA-256。安装前经 `POST /api/shutdown` 让后台服务断开硬件并退出（有编译、烧录任务时返回 409）；[installer.nsh](../src-tauri/installer.nsh) 把仍被 MCP 进程占用的 `trace-capture.exe` 改名挪开。`daemon_is_ready()` 发现后台服务版本较旧且空闲时会让它退出，由新版接替。
   - 为避免重打包兼容性问题，[tauri.conf.json](../src-tauri/tauri.conf.json) 中配置了原生对话框、WebView2 CSP 与 `ProbeDock.html` 资源打包。
3. **前端工作台（`src/`）**：
   - [workbench.tsx](../src/workbench.tsx)：`useWorkbench()` 集中全部状态与操作（轮询、连接、编译烧录、日志筛选、自动保存），界面组件只负责展示；[workbenchRules.ts](../src/workbenchRules.ts) 是可单测的判断规则。设置改动 400ms 后自动保存，文本框等失去焦点再存；录制空间上限会删除旧文件，由「应用」按钮触发。
   - [Shell.tsx](../src/Shell.tsx)：左侧导航、顶栏、状态栏和停靠在日志旁的面板；[DevicePane.tsx](../src/DevicePane.tsx)、[ProjectPane.tsx](../src/ProjectPane.tsx)、[DebugPane.tsx](../src/DebugPane.tsx) 是三个面板，[SettingsPage.tsx](../src/SettingsPage.tsx) 是设置页。
   - [LogWorkspace.tsx](../src/LogWorkspace.tsx)：日志工具栏、各栏的连接控制、发送栏和首次使用引导；[LogPane.tsx](../src/LogPane.tsx)：虚拟化日志列表（前缀和偏移 + 行高缓存 + `ResizeObserver`），首帧读 `tail=1000`。
   - [UpdatePanel.tsx](../src/UpdatePanel.tsx)：更新状态与「关于与更新」。CI 用 [desktop-smoke.mjs](../scripts/desktop-smoke.mjs) 打开安装后的真实界面，核对状态栏版本并截图。
   - [WaveformDock.tsx](../src/WaveformDock.tsx) & [plotUtils.ts](../src/plotUtils.ts)：Canvas 多通道示波器渲染引擎，支持 `叠加 / 分轨 / 共享Y轴` 三模式、图例悬停高亮、`全显` 一键恢复、平直线防遮挡错开、不可变 `frozenSamples` 暂停快照（跨 `4000` 点环形淘汰依然定格并精确计数）、零分配 `summarizeTelemetrySeries`，以及 `collectChannelPoints` 对窗口外孤立单点的过滤；横轴可在真实时间与样本序号间切换。
   - [DevicePanel.tsx](../src/DevicePanel.tsx) & [devices.ts](../src/devices.ts)：设备切换标签与设备管理卡片。
   - [projectConfig.ts](../src/projectConfig.ts)：换工程时清空旧工程的目标、芯片、RTT 地址、SVD 与固件路径。执行编译、烧录、连接前先提交界面配置，AI 端修改配置后界面自动跟随。

---

## 本地 HTTP API 一览（`127.0.0.1:37651`）

写请求使用 `Content-Type: application/json` 和 `Authorization: Bearer <token>`。带 `Origin` 的请求须来自当前回环地址。令牌生成后保存在当前用户的数据目录中，Windows 上为 `%LOCALAPPDATA%\Tracebench\http-token`。桌面端与 MCP 自动读取，浏览器通过 `--browser-url` 获得会话凭据。

实时日志增量读取时，将上次返回的 `session` 随 `after` 一起提交。会话变化时，服务从新会话首条开始读取。历史回放用 `next_offset` 续页，响应受行数和字节数共同限制，`null` 表示已到末页。

`/api/wait` 与 `/api/expect` 省略 `after` 时，只匹配最近一次上位机动作（发送、复位、烧录、供电、连接、标记）之后的设备输出，避免命中上一轮的旧日志；传 `after=0` 可搜索整个会话。

### 状态、日志与会话
- `GET /`：返回内置单文件网页版 `ProbeDock.html`
- `GET /api/status`（可选 `?refresh=1`）：返回环境探测、配置、探针、RTT 通道、服务版本 `version` 与当前 Epoch
- `GET /api/ports` / `GET /api/probes`：枚举可用串口 / 在线探针
- `GET /api/logs`：按游标读取日志（支持 `after`, `session`, `limit`, `tail`, `epoch`, `source`, `device`, `channel`, `contains`, `raw`, `compact`）
- `GET /api/logs/summarize` / `GET /api/logs/compare`：日志模板汇总与跨 Epoch 对比
- `GET /api/wait` / `POST /api/expect` / `POST /api/snapshot`：日志模式等待、序列断言与全局快照
- `GET /api/sessions` / `GET /api/sessions/read` / `POST /api/session/mark`：历史 `.jsonl` 列举、分页回放与插入 Epoch 标记

### 硬件独立控制与编译调试
- `POST /api/jlink/connect` / `POST /api/jlink/disconnect`：单独连接或断开 J-Link / probe-rs 链路
- `POST /api/uart/connect` / `POST /api/uart/disconnect` / `POST /api/uart/lines`：单独打开/关闭串口与控制 DTR/RTS
- `POST /api/connect` / `POST /api/disconnect`：一键全连（一端失败返回 `partial_warning` 不阻断另一端）或全断
- `POST /api/shutdown`：断开全部硬件并退出服务，供软件更新使用；正在编译或烧录时返回 409
- `POST /api/send` / `POST /api/framing`：发送 RTT/UART 数据与在线切换 `line`/`raw` 帧模式
- `GET /api/capabilities`（可选 `?device=`）：各设备的功能清单、替代办法与推荐步骤
- `GET /api/devices` / `POST /api/devices`：列出设备；添加、切换、改名或删除
- `GET /api/config` / `POST /api/config`：读取与持久化全局配置
- `POST /api/project/inspect` / `POST /api/build` / `POST /api/flash`：工程解析、编译与烧录（回读一致才跳过擦写）
- `POST /api/target/reset` / `halt` / `go` / `diagnose` / `power`：目标运行控制、Fault 现场抓取与 5V 供电（或外部电源脚本）
- `POST /api/swo` / `POST /api/mem/read` / `write` / `POST /api/symbols` / `POST /api/var/read` / `write`：SWO、内存及 ELF 变量读写
- `POST /api/svd/peripherals` / `read`：CMSIS-SVD 外设列表与寄存器位域实时解码；整外设读取默认跳过有读副作用的寄存器并列入 `skipped`
- `POST /api/debug/breakpoint` / `watchpoint` / `step` / `wait_halt`：硬件断点、DWT 数据观察点与单步调试

---

## 遥测波形数据协议

`WaveformDock` 自动从非 `SYS` 日志行与 Raw HEX 帧中抽取多通道序列：
1. **键值对（`key=value`）**：例如 `sensor: imu temp=36.4 C · loop=1000 us`、`adc vref=3298 mV vbat=4182 mV`。
2. **VOFA+ FireWater 文本**：例如 `1.5, -2.25, 3300` 或带前缀 `motor: 10.0, 20.5`。
3. **VOFA+ JustFloat 二进制帧**（开启 `Raw HEX` 时）：自动跨分片拼接小端 `float32[]` 并识别帧尾 `00 00 80 7F`。
