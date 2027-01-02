<p align="center">
  <img src="src-tauri/icons/icon.svg" alt="ProbeDock" width="84" height="84" />
</p>

# ProbeDock

> 当前版本：**`v0.0.6`** ｜ 开源协议：[Apache License 2.0](LICENSE)

Windows x64 嵌入式 AI 闭环硬件在环（HIL）开发与调试工作台。桌面端采用 **Tauri 2 + React 19 + TypeScript**，底层独立 Rust 守护进程 `trace-capture.exe` 负责跨电脑环境自动探测、双引擎调试探针连接（SEGGER **J-Link DLL 直连** / **`probe-rs`**）、多工具链编译与固件烧录、Cortex-M 现场诊断、CMSIS-SVD 寄存器解码、实时示波器波形与 **MCP 闭环调试调度**。

> 详细架构与协议请见：[架构说明](docs/ARCHITECTURE.md) ｜ [34 个 MCP 工具参考手册](docs/MCP_TOOLS.md)

---

## 核心特性

### 1. 跨电脑通用自动探测与驱动体检
- 自动从 Windows 注册表与常见路径探测 **SEGGER J-Link**（`JLink_x64.dll`，按版本号数值降序优选）、**Keil MDK**（`UV4.exe`）、**STM32CubeCLT**、**CMake**、**Ninja**、**arm-none-eabi-gcc**、**IAR `iarbuild`**、**CMSIS-Toolbox `cbuild`**、**Cargo**、**`probe-rs`** 与本机串口。
- 通过 Windows SetupAPI 扫描 USB 调试探针（VID `1366` / `0483` / `2E8A` / `0D28` / `303A`）并识别驱动状态（SEGGER 原生驱动 vs WinUSB / STTub），辅助排查直连失败问题。

### 2. J-Link RTT 与串口独立控制 + 双探针引擎
- **J-Link / RTT 与串口 UART 独立解耦**：两栏日志的标题处可以分别连接、断开调试器和串口，也可以点顶部的「连接设备」同时连接（一侧失败不影响另一侧）。
- **双引擎后端**：默认直连 `JLink_x64.dll` 与 Keil 共存；内置 `probe-rs` 后端支持 ST-Link、CMSIS-DAP、WCH-Link、乐鑫自带的 USB 调试口与 RISC-V 芯片（烧录、RTT、断点、DWT 观察点、单步、内存、复位与核心现场读取，拔插后自动重连）。SWO、J-Link 5V 供电、Core / NRST 引脚复位仅 J-Link 后端支持，probe-rs 下会明确报错；断电重启可配置外部电源脚本。

- **一个产品多颗芯片**（如 ESP32-S3 主控 + STM32）：在「设备 → 多颗芯片」添加，顶部点名称切换。每个设备各存一套工程、芯片、探针和串口设置。
  - 探针和串口各能连接一路，可以分属不同设备，例如探针连 STM32、串口看 ESP32；切换设备不会断开已有连接。
  - 每行日志标明来自哪个设备，可在「⚙ 显示」中筛选；重启循环按设备分别统计。
  - 探针连着另一颗芯片时，复位、读写内存等操作会被拦下，避免误操作。

### 3. 多工具链编译与智能烧录闭环
- 原生解析 **Keil `.uvprojx` / `.uvmpw`**、**CMake + Ninja / File API (`codemodel-v2`)**、**ESP-IDF**、**CMSIS `cbuild`**、**IAR `.ewp/.eww`**、**Rust `Cargo.toml`** 与自定义 Shell 构建命令。CMake 工程含多个可执行目标时，目标名写成 `preset::target`。
- **ESP-IDF（ESP32 系列）**：自动查找已安装的 IDF（也可在「设置 → 工具路径」中指定目录），用 `idf.py` 编译，经串口用 `esptool` 烧录，不需要调试器。
  - 默认全部烧录：引导程序、分区表、程序，以及工程里随固件烧录的分区（图片、字库等）。勾选「仅程序」只更新程序，速度更快；改过分区表、引导程序或资源后要全部烧录一次。
  - 正在看日志时会自动让出串口，烧录结束后重新打开。复位通过串口 RTS 完成。
  - 首次编译会编译整个 SDK，通常需要几分钟。启用了 Flash 加密的工程会拒绝烧录，请用官方工具处理。
- **ESP32 在线调试（按需）**：在日志区的「调试器」旁点「连接」后可暂停、单步、下断点、读写内存和变量、诊断崩溃现场（异常原因、出错地址、调用栈）。
  - S3 / C3 / C5 / C6 / C61 / H2 / P4 / S31 用芯片自带的 USB 口，一根线同时看日志和调试；ESP32 / S2 / C2 没有这个口，需外接 JTAG 调试器（如 ESP-Prog）。ST-Link 不能用于 ESP32。
  - Windows 上连不上时先装驱动：`idf-env.exe driver install --espressif`，或在 ESP-IDF 安装器里勾选 WinUSB support for JTAG。
  - 连接期间看门狗会关闭；程序崩溃时停在出错处，不打印 Backtrace 也不重启。查看门狗问题或长时间运行时请断开并复位一次。
  - 通常只有 2 个硬件断点；不支持数据观察点；RISC-V 型号（C / H / P 系列）只给出当前位置和上一级调用者。
- 烧录、RTT 定位和符号解析只使用**当前工程最近一次编译**的产物；编译失败后拒绝烧录旧固件，产物无法唯一确定时会提示指定，不做猜测。
- 烧录前核对探针序列号、芯片型号和接口，与当前连接不一致时先重连；指定的探针不在线时报错，不改用其他探针。
- 与上次烧录的固件相同、且**回读芯片内容一致**时才跳过擦写直接复位；烧录过程显示进度；汇总 Flash / RAM 占用及增量变化；支持正常复位 / Core 软复位 / NRST 引脚复位与 J-Link 5V 目标供电控制。
- **STM32 / GD32 读保护（可选，默认关闭）**：「工程 → 读保护」可开启烧录前自动解除（**会全片擦除**）与烧录后自动加锁（RDP Level 1）。
  - STM32：F0 / F1 / F2 / F3 / F4 / F7 / G0 / G4 / C0 / L0 / L1 / L4 / L5 / U0 / U3 / U5 / H7 / WL。L5 / U3 / U5 启用 TrustZone、U0 / U3 / U5 设置了 OEM1 密码、WL 启用安全区时会拒绝操作。
  - GD32：F10x / F1x0 / F20x / F30x / F3x0 / F403 / F4xx / E10x / E23x / E50x / C10x / L233（对应官方的“低级别保护”）。GD32 芯片请直接选择 GD32 型号，不要用 STM32 型号代替。
  - J-Link 与 probe-rs 后端通用。操作前核对芯片 ID、内核或选项字节布局，与所选型号不符时拒绝执行。
  - 不支持：H5 / H7R / H7S（没有 RDP，改用产品生命周期状态，误操作可能永久锁死）、WB（解除保护可能损坏 ST 无线固件）、WBA / WB0 / WL3（控制器或流程不同，未适配）、N6（无片内 Flash）、GD32 的 W51x / H7xx / A50x 与 RISC-V 系列（控制器不同，未适配）。
  - 加锁前先回读校验固件；加锁后断开调试器，目标需**重新上电**才能运行，RTT 与在线调试不再可用。不提供不可逆的 Level 2。
  - 芯片已加保护而未开启自动解除时，烧录会报错停止，不会擦除芯片。若 J-Link 软件曾勾选“记住”自动解锁，请在 J-Link Configurator 中重置该选项。
- **Bootloader 安全 RTT 重连同步**：烧录或复位放行芯片前先清理旧 RAM 中的 `"SEGGER RTT"` 魔数，并等待 Bootloader 跳转至 APP 初始化控制块与额外 Up 通道（如 `RTT#1 Telemetry`）后再挂载 RTT；自动解析的地址只用于当次连接，不会写进配置影响其他工程。

### 4. 在线调试、CMSIS-SVD 解码与 Cortex-M 死机诊断
- 支持按地址或 ELF 符号读写目标内存及 C 全局/静态变量、硬件断点、Cortex-M DWT 数据观察点、单步执行与 SWO/ITM Trace。写变量要求符号名完全匹配，类型宽度须与符号大小一致。
- 读取整个外设时跳过读操作有副作用的寄存器（DR、FIFO、读清零），需要时可单独读取。
- **实时目标保护**：开启后断言超时与快照不再自动暂停 CPU，适合电机、电源类设备。
- **按芯片系列适配**：复位原因（看门狗、软件、掉电等）支持 STM32 F0–F4 / F7 / G0 / G4 / C0 / L0 / L1 / L4 / L5 / U0 / U3 / U5 / H5 / H7 / WB / WBA / WB0 / WL / WL3 与 GD32 F10x / F1x0 / F20x / F30x / F3x0 / F403 / F4xx / C10x / E10x / E23x / E50x / L233；暂停芯片时自动冻结看门狗（WB0、N6 除外），避免停在断点时被复位。
- **芯片型号覆盖**：烧录、断点、内存、变量等走通用机制，新型号一般不用单独适配。probe-rs 内置除 WL3 外的 STM32 单片机系列和 11 个乐鑫型号；没有收录的 Cortex-M 型号会按内核连接，可以调试但不能烧录，烧录请用 J-Link。不支持 STM32MP1 / MP2（运行 Linux 的处理器）。
- **ESP32 崩溃定位**：串口出现 `Backtrace` 或异常寄存器时，自动在下一行给出函数和源码行号，不需要调试器。
- 内置 DWARF 源码行号解析与 Cortex-M0/M0+/M3/M4/M7/M33 异常栈帧反解、Reset Reason（如 `RCC->CSR`）读取与 CMSIS-SVD 外设位域自动解码。

### 5. 紧凑工作台 UI、示波器级波形与 MCP 闭环
- **界面布局**：左侧导航打开「设备」「工程」「调试」面板，面板停靠在日志旁边，可以拖动宽度或收起，不遮挡日志；「录制」查看以前的日志，「设置」管理外观、录制、工具路径、AI 接入和软件更新。顶部切换芯片、编译烧录和控制运行。底部状态栏显示后台服务、任务进度、版本和更新状态。还没连接时，日志区显示开始步骤。
- **设置自动保存**：改完即生效，没有保存按钮；录制空间上限会删除旧文件，需要点「应用」。
- **日志查看**：「分屏 / 合并 / RTT / 串口」四种显示方式，只有一颗乐鑫芯片时默认只看串口。工具栏可筛选、按级别或芯片过滤、查找（`Ctrl+F`）；排除、正则、轮次、通道、时间格式和十六进制在「显示选项」里。发送的内容用紫色标出，不会触发 `expect_logs` 和波形。
- **万行级虚拟滚动与稳定贴底**：日志流采用行高估算+实测缓存虚拟滚动，4000 行缓冲下仅渲染视口几十行 DOM；首帧直读内存 `tail=1000` 并配合链式非重入轮询、`ResizeObserver` 护栏与「自动滚动 / 回到最新」保持 60fps 跟手。
- **示波器级多通道遥测波形**：解析 `key=value`、FireWater CSV 与 Raw HEX JustFloat（`float32[] + 00 00 80 7F`）；支持 **叠加（平直线自动错开） / 分轨（独立水平轨道） / 共享 Y 轴** 三种视图、图例悬停高亮与「全显」一键恢复、自动屏蔽窗口外一次性单点噪声、框选放大 / 拖动平移 / 滚轮缩放、`暂停看图` 冻结不可变快照并累计后台真实新增点数、时间轴 / 序号轴切换、统计表与导出 CSV。
- **AI 知道什么能用**：`get_capabilities` 按芯片、调试器和当前连接列出每项功能能否使用、不能用时的替代办法、常见目标的推荐步骤和注意事项；芯片做不到的操作会直接拦下并说明改用什么。
- **Epoch 测试轮次分段 & 死机环告警**：每次烧录、复位或手动点击状态栏的「新起一轮」均切分新测试轮次；设备**自行重启**（内核复位标志或启动横幅识别）在 60 秒内合计启动约 4 次时触发重启循环告警，上位机主动复位和烧录不计入。

---

## 目录结构

```text
.
├── capture/                  # Rust 后台守护进程、探针/串口引擎、工具链构建与 MCP 服务 (trace-capture)
│   ├── Cargo.toml
│   └── src/
│       ├── lib.rs            # HTTP 服务 (:37651)、会话与 Epoch 存储、闭环调试协调
│       ├── mcp.rs            # MCP (JSON-RPC 2.0) stdio 服务端（34 个闭环工具）
│       ├── jlink.rs          # SEGGER JLink_x64.dll FFI 直连、RTT、断点/DWT、Fault 诊断
│       ├── probe.rs          # probe-rs 后端（ST-Link / CMSIS-DAP / RISC-V 等）
│       ├── input.rs          # 同步串口管理 (COM)、Telnet RTT 与 UTF-8/Raw HEX 分帧
│       ├── build.rs / keil.rs# Keil / CMake / cbuild / IAR / Cargo 多工具链解析与构建
│       ├── espidf.rs         # ESP-IDF 环境定位、idf.py 编译与 esptool 串口烧录
│       ├── firmware.rs       # HEX/ELF/BIN 固件段解析（回读校验与容量统计）
│       ├── protection.rs     # STM32 / GD32 读保护解除与加锁（两种后端共用）
│       ├── chip.rs           # 各系列芯片的内核、复位标志与看门狗冻结寄存器
│       ├── capability.rs     # 各芯片能用什么、替代办法与推荐步骤
│       ├── progress.rs       # 编译/烧录任务进度
│       ├── elf.rs / svd.rs   # ELF/DWARF 符号行号解析与 CMSIS-SVD 位域解码
│       ├── discover.rs       # 注册表与 SetupAPI USB/工具链自动探测
│       └── config.rs         # 配置持久化与标准化
├── src/                      # React 19 + TypeScript 前端桌面/网页工作台
│   ├── main.tsx              # 界面入口，组合下面各部分
│   ├── workbench.tsx         # 全部状态与操作；workbenchRules.ts 为其中的判断规则
│   ├── Shell.tsx             # 导航、顶栏、状态栏、停靠面板
│   ├── DevicePane.tsx / ProjectPane.tsx / DebugPane.tsx # 三个面板
│   ├── SettingsPage.tsx / UpdatePanel.tsx # 设置页、软件更新
│   ├── LogWorkspace.tsx / LogPane.tsx # 日志区与虚拟滚动列表
│   ├── Dialogs.tsx / ui.tsx  # 录制回放、通知、通用控件
│   ├── WaveformDock.tsx      # 多通道交互示波器波形控件
│   ├── ConnectionSettings.tsx# 折叠式板卡预设与动态串口扫描器
│   ├── api.ts                # Tauri IPC / HTTP 双通道客户端
│   ├── DevicePanel.tsx / devices.ts # 多设备切换与管理
│   ├── projectConfig.ts      # 换工程时的配置归属与清理规则
│   ├── logUtils.ts / plotUtils.ts / boardPresets.ts / types.ts / style.css
├── src-tauri/                # Tauri 2 桌面壳（直接构建为 ProbeDock.exe，内嵌前端资源与 --capture 兜底）
│   ├── Cargo.toml            # 定义 [[bin]] name = "ProbeDock"
│   ├── tauri.conf.json
│   ├── icons/                # 应用图标 (.ico / .png)
│   └── src/main.rs
├── scripts/                  # build-single.mjs 打包单文件网页；third-party-licenses.mjs 生成第三方许可证清单；其余供 CI 检查安装包
├── tests/                    # Node 原生单测 (npm run test:ui)
└── docs/                     # 架构与 MCP 工具详细文档
```

---

## 快速使用

### 方式一：桌面便携版
不想自己编译时，可在 [Releases](https://github.com/Bin-L/ProBeDock/releases) 下载安装包 `ProbeDock_<版本>_x64-setup.exe` 或免安装压缩包 `ProbeDock-v<版本>-win64.zip`。未发布的版本可在 Actions 页面某次成功的 CI 运行底部下载（需登录 GitHub，保留 30 天）。程序没有代码签名，Windows 可能提示“未知发布者”。

将编译产物 `ProbeDock.exe` 与 `trace-capture.exe`（以及可选的浏览器单文件页面 `ProbeDock.html`）放在同一目录，在预装 Edge WebView2 Runtime 的 Windows 10/11 上双击 `ProbeDock.exe` 即可使用，无需安装向导：
- **仅连接串口**：在日志区的「串口」旁选择端口（如 `COM3`）→ 点 **打开**；
- **连接 J-Link RTT**：在「工程」里选择工程（自动识别芯片型号），或在「设备」里填写型号 → 在日志区的「调试器」旁点 **连接**；
- **单独复制 `ProbeDock.exe`**：内部通过 `--capture` 自带 J-Link DLL + 串口基础服务；如需 `probe-rs` 多探针及外部 AI 挂载 `--mcp`，请保留同目录下的 `trace-capture.exe`。

### 在线更新
右下角状态栏一直显示当前版本和更新状态，点它打开「设置 → 关于与更新」。软件启动时和之后每 6 小时检查一次，有新版本时顶部出现「更新到 x.y.z」按钮；也可以手动点「检查更新」，检查失败会写明原因。点「下载并安装」后，软件会断开设备、装到原目录并自动重新打开；正在编译或烧录时不会安装。免安装版会打开安装向导，装好后请改用安装版。

- 手动运行新版安装包时默认「直接覆盖安装」，不需要先卸载；设置和录制的日志都会保留。
- 更新只从 `update.orivo.top` 读取版本信息和安装包，不上传设置或日志。和访问任何网站一样，更新服务器能看到你的 IP 地址，请求里还带有当前软件版本号。安装包须通过发布签名和 SHA-256 校验才会运行。
- AI 工具里的 MCP 进程更新时不会被打断，重新连接 MCP 后使用新版。
- 0.0.3 及更早的版本没有这个功能，需要手动安装一次新版。

### 方式二：命令行独立启动 / 浏览器访问
后台守护进程固定监听 `http://127.0.0.1:37651`（同一时刻仅运行一个实例）：

直接打开普通地址可以查看状态和日志。需要在浏览器修改设置或操作设备时，运行 `.\trace-capture.exe --browser-url`，在本机打开输出的地址。该地址包含访问令牌，请按凭据保管。桌面端和 MCP 会自动读取同一 Windows 用户的本机凭据。

```powershell
.\trace-capture.exe --check                              # 打印探测到的 J-Link DLL / Keil / CubeCLT / USB 探针与串口
.\trace-capture.exe --serve                              # 启动后台待命服务（搭配浏览器或 ProbeDock.html 使用）
.\trace-capture.exe --demo                               # 启动模拟硬件流演示
.\trace-capture.exe --device STM32F407ZG --uart COM3 --baud 115200
.\trace-capture.exe --rtt 19021 --uart COM3 --out D:\logs
```

### 方式三：接入 AI（Codex / Antigravity / Claude Code）MCP 闭环

在 AI 客户端的 MCP 配置中加入以下条目（将路径替换为实际位置）：

```toml
[mcp_servers.probedock]
command = 'D:\ProbeDock\trace-capture.exe'
args = ["--mcp"]
```

完整 34 个工具清单、参数说明与闭环用法请查阅 [docs/MCP_TOOLS.md](docs/MCP_TOOLS.md)。

---

## 从源码构建与测试

### 应用图标

D 组的标准母版为 `src-tauri/icons/icon.svg`，16、24 px 使用 `icon-small.svg`。更新图标时同步目录内的 PNG 和七档 Windows ICO，以及 `src/probedock-icon.png`（64 px）。后者供网页标签和单文件离线版使用，更新后运行 `npm run build` 重新嵌入。

### 环境依赖
- **Node.js** >= 22.12（前端构建与 `node --test` 单测）
- **Rust MSVC 工具链** + **Windows C++ Build Tools**
- **Tauri CLI 2**（如 `cargo install tauri-cli --version "^2"`）
- *(可选)* **NSIS**（仅生成 Windows `Setup.exe` 安装包时需要）

### 常用命令

```powershell
# 1. 安装前端依赖
npm install

# 2. 运行前后端测试与类型检查
npm run test:ui
npx tsc --noEmit
cargo test --manifest-path capture/Cargo.toml
# 桌面端内嵌的采集服务不含 probe-rs，改动后端时一并验证
cargo test --no-default-features --lib --manifest-path capture/Cargo.toml

# 3. 单独构建前端与单文件 ProbeDock.html
npm run build

# 生成第三方许可证清单 dist/THIRD-PARTY-LICENSES.txt（构建桌面端时会自动执行）
npm run licenses

# 4. 构建后台守护进程 Release
npm run capture

# 5. 构建桌面客户端 Release（免安装便携 exe，输出为 src-tauri/target/release/ProbeDock.exe）
cargo tauri build --no-bundle

# 6. 若本机已安装 NSIS，可生成安装向导 Setup.exe
cargo tauri build
```

---

## 发布新版本

1. 把 `package.json`、`package-lock.json`、`capture` 和 `src-tauri` 的 `Cargo.toml` / `Cargo.lock`、`tauri.conf.json` 及本文开头的版本号改为同一个更高的版本，用 CI 产出安装包。
2. 用发布工具上传安装包。令牌和私钥只放在发布者本机，不进仓库：

```bash
python3 sfpub_cli.py publish --server <发布服务地址> \
  --token "sfp_<id>_<secret>" --app probedock --version <版本> \
  --notes "更新说明" --file win=./ProbeDock_<版本>_x64-setup.exe \
  --key ~/.config/sfpub/keys/probedock.key
```

软件名 `probedock`、字段 `win` 与签名公钥写在 `capture/src/update.rs`。软件只接受带有效签名的版本，所以**私钥必须备份**：丢失后只能更换公钥，已安装的旧版本无法再自动更新。

### 修改后自行分发

直接编译本仓库得到的软件仍会连接官方更新服务器，发现更高版本时会提示更新，装上后就变回官方版。要分发自己的修改版，请先改 `capture/src/update.rs`：

- `SERVER`、`APP`：换成自己的更新地址和软件名；
- `PUBLIC_KEY`：换成自己的签名公钥，并同步更新测试 `accepts_a_signature_from_the_real_publish_tool` 里的签名。

---

## 配置与数据存储
- 配置文件默认位于 `%LOCALAPPDATA%\Tracebench\config.json`，可通过环境变量 `TRACEBENCH_CONFIG` 或 `--config` 覆盖。
- 从旧版本升级时，若配置中已有工程路径，会清除一次旧的 RTT 地址与固件路径（旧版会自动回填，可能属于其他工程）；手动填写过的需重新填写。
- 「设备」里可设置不自动暂停芯片和外部电源脚本；「设置 → 日志录制」可设置录制空间上限（默认 0，不自动删除）和识别设备重启的日志。外部电源脚本（`{action}` 替换为 `on` / `off` / `cycle`，也可读取环境变量 `PROBEDOCK_POWER_ACTION`）。
- 会话录制文件（`.jsonl`）保存在工作目录 `recordings/`、Tauri 应用数据目录或 `--out` 指定目录中，支持界面离线分页回放与 AI 读取分析。

---

## 开源协议

本项目基于 [Apache License 2.0](LICENSE) 发布。

软件包含的第三方组件及其许可证原文列在 `THIRD-PARTY-LICENSES.txt`，随安装包和免安装版一起提供。清单在构建时按锁定的依赖自动生成；依赖没有自带许可证原文时，构建会报错，请把原文补到 `scripts/licenses/`。
