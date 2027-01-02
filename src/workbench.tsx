import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type React from "react";
import { api, isDesktop, setRequestDevice } from "./api";
import { coreDebugBlocked, devicesInRows, isEsp, type DeviceAction } from "./devices";
import {
  DEFAULT_MACROS,
  filterRows,
  findMatchIndices,
  type MacroChip,
  type TimeMode,
  type ViewMode,
} from "./logUtils";
import { collectTelemetryRows, type TelemetrySample, type TelemetryStreams } from "./plotUtils";
import { normalizeProjectPath, projectPatch, type ProjectTargetChoice } from "./projectConfig";
import type {
  AppConfig,
  BuildResult,
  DaemonStatus,
  DecodedRegisterValue,
  FlashResult,
  KeilProjectInfo,
  Row,
  SessionFileSummary,
  SessionReadPage,
  SkippedRegister,
  SvdPeripheralSummary,
  TargetDiagnosis,
  UnifiedProjectInfo,
} from "./types";
import { useUpdate } from "./UpdatePanel";
import { defaultTxTarget, defaultViewMode, toastDuration } from "./workbenchRules";

const RETAIN = 4000;

const EMPTY_CONFIG: AppConfig = {
  jlink_dir: null,
  uv4_path: null,
  project_path: null,
  target_name: null,
  device: null,
  interface: "SWD",
  speed_khz: 4000,
  probe_serial: null,
  rtt_mode: "direct",
  rtt_telnet_port: 19021,
  rtt_address: null,
  uart_port: null,
  uart_baud: 115200,
  uart_data_bits: 8,
  uart_parity: "N",
  uart_stop_bits: 1,
  uart_dtr: true,
  uart_rts: false,
  uart_flow_control: "none",
  svd_path: null,
  power_cycle_cmd: null,
  out_dir: null,
  custom_build_cmd: null,
  custom_firmware_path: null,
  probe_backend: "auto",
  rtt_framing: "line",
  uart_framing: "line",
  boot_banner_regex: null,
  no_auto_halt: false,
  auto_unlock_protection: false,
  auto_lock_protection: false,
  recordings_max_mb: 0,
  toolchain: null,
  flash_baud: 460800,
  idf_path: null,
  active_device: null,
};

const DEMO_SAMPLE: [Row["source"], string][] = [
  ["RTT", "\x1b[32mboot: STM32F407ZGT6 · ProbeDock Cockpit Demo\x1b[0m"],
  ["UART", "USART1 initialized @ 115200 8N1 (DTR=1, RTS=0)"],
  ["RTT", "clock: SYSCLK=168000000 Hz · HCLK=168000000 Hz"],
  ["RTT", "rtt: _SEGGER_RTT ch0 Terminal (1024 B · NO_BLOCK_SKIP)"],
  ["SYS", "TX UART: AT"],
  ["UART", "\x1b[36mAT+VERSION -> v1.4.2-hil\x1b[0m"],
  ["RTT", "sensor: imu temp=36.4 C · loop=1000 us"],
  ["UART", "\x1b[33mWARN uart dma half-transfer watermark reached\x1b[0m"],
  ["RTT", "pid: setpoint=1200 rpm · actual=1198 rpm"],
  ["UART", "adc: vref=3298 mV · vbat=4182 mV"],
  ["SYS", "=== EPOCH 1: DEMO STREAM ==="],
];

export type ColorSchemePref = "dark" | "light" | "light dark";
/** 停靠在日志旁边的面板。 */
export type Panel = "device" | "project" | "debug";
export type DebugTab = "diagnose" | "svd" | "bench";
export type SettingsSection = "general" | "recording" | "tools" | "ai" | "about";
export type ResetMode = "normal" | "core" | "pin";

const EMPTY_ROWS: Row[] = [];
const EMPTY_FILTER_RESULT = { rows: EMPTY_ROWS, filterError: "" };
const EMPTY_FIND = { indices: [] as number[], error: "" };
const EMPTY_FIND_SET = new Set<number>();

export interface ToastNotice {
  id: number;
  kind: "ok" | "err" | "warn";
  text: string;
  ts: number;
  count: number;
  actionLabel?: string;
  onAction?: () => void;
}

const PANEL_KEY = "probedock.panel";

function savedPanel(): Panel | null {
  try {
    const v = localStorage.getItem(PANEL_KEY);
    return v === "device" || v === "project" || v === "debug" ? v : null;
  } catch {
    return null;
  }
}

/** 工作台的全部状态与操作。界面组件只负责展示，都从这里取。 */
export function useWorkbench() {
  const [mode, setMode] = useState<"live" | "demo">(
    isDesktop() || location.port === "37651" ? "live" : "demo"
  );
  const [colorScheme, setColorScheme] = useState<ColorSchemePref>(() => {
    try {
      const s = localStorage.getItem("tracebench.colorScheme");
      if (s === "light" || s === "dark" || s === "light dark") return s;
    } catch {}
    return "dark";
  });

  const [panel, setPanelState] = useState<Panel | null>(savedPanel);
  const [debugTab, setDebugTab] = useState<DebugTab>("diagnose");
  /** 打开设置页时为所在的分区。 */
  const [settings, setSettings] = useState<SettingsSection | null>(null);
  const setPanel = useCallback((next: Panel | null) => {
    setPanelState(next);
    setSettings(null);
    try {
      if (next) localStorage.setItem(PANEL_KEY, next);
      else localStorage.removeItem(PANEL_KEY);
    } catch {}
  }, []);

  const [liveRows, setLiveRows] = useState<Row[]>([]);
  const [historyRows, setHistoryRows] = useState<Row[] | null>(null);
  const logViewRevision = useRef(0);
  const rows = historyRows ?? liveRows;
  const [viewChoice, setViewMode] = useState<ViewMode | null>(null);
  const [timeMode, setTimeMode] = useState<TimeMode>("abs");
  const [channelFilter, setChannelFilter] = useState("ALL");
  const [epochFilter, setEpochFilter] = useState("ALL");
  const [severity, setSeverity] = useState<"ALL" | "WARN+" | "ERROR">("ALL");
  const [query, setQuery] = useState("");
  const [exclude, setExclude] = useState("");
  const [useRegex, setUseRegex] = useState(false);
  const [ansiEnabled, setAnsiEnabled] = useState(true);
  const [newestFirst, setNewestFirst] = useState(false);
  const [autoScroll, setAutoScroll] = useState(true);
  const [autoScrollPulse, setAutoScrollPulse] = useState(0);
  const [lineWrap, setLineWrap] = useState(true);
  const [hideEmpty, setHideEmpty] = useState(false);

  const [findText, setFindText] = useState("");
  const [findCursor, setFindCursor] = useState(0);
  const findInputRef = useRef<HTMLInputElement>(null);

  const [daemonStatus, setDaemonStatus] = useState<DaemonStatus | null>(null);
  /** 采集服务没有响应时的原因。 */
  const [serviceError, setServiceError] = useState<string | null>(null);
  const [cfg, setCfg] = useState<AppConfig>(EMPTY_CONFIG);
  const configLoadedRef = useRef(false);
  const dirtyConfigRef = useRef(false);
  // 每次本地编辑或提交都递增，用来丢弃在途的旧状态响应。
  const configRevRef = useRef(0);
  const lastDaemonCfgRef = useRef("");
  // 表单里的目标/芯片/RTT/SVD 等字段当前属于哪个工程。
  const projectOwnerRef = useRef<string | null>(null);

  const patchCfg = (patch: Partial<AppConfig>) => {
    dirtyConfigRef.current = true;
    configRevRef.current += 1;
    setCfg((prev) => ({ ...prev, ...patch }));
  };

  const acceptConfig = useCallback((st: DaemonStatus) => {
    dirtyConfigRef.current = false;
    configRevRef.current += 1;
    lastDaemonCfgRef.current = JSON.stringify(st.config);
    projectOwnerRef.current = st.config.project_path;
    setCfg(st.config);
  }, []);

  /** 编译、烧录、连接都以守护进程里的配置为准，执行前先提交未保存的修改。 */
  const cfgRef = useRef(cfg);
  cfgRef.current = cfg;
  const commitQueueRef = useRef<Promise<void>>(Promise.resolve());
  const switchingDeviceRef = useRef(false);
  const commitConfig = (): Promise<void> => {
    // 逐个保存：自动保存和切换芯片同时发生时，晚到的旧内容不能存到另一颗芯片上。
    const run = commitQueueRef.current.then(saveDirtyConfig);
    commitQueueRef.current = run.catch(() => {});
    return run;
  };
  const saveDirtyConfig = async () => {
    if (!dirtyConfigRef.current) return;
    const rev = configRevRef.current;
    const res = await api.saveConfig(cfgRef.current);
    lastDaemonCfgRef.current = JSON.stringify(res.config);
    if (configRevRef.current === rev) {
      dirtyConfigRef.current = false;
      configRevRef.current += 1;
      projectOwnerRef.current = res.config.project_path;
      setCfg(res.config);
    }
  };

  const [projectInfo, setProjectInfo] = useState<KeilProjectInfo | null>(null);
  const [unifiedProject, setUnifiedProject] = useState<UnifiedProjectInfo | null>(null);
  const toolchainOverride = cfg.toolchain || "auto";
  const devices = daemonStatus?.devices ?? [];
  const multiDevice = devices.length > 0;
  const activeDevice = cfg.active_device ?? null;
  setRequestDevice(activeDevice);
  const isEspIdf = Boolean(daemonStatus?.esp_idf);
  const isEspChip = isEspIdf || isEsp(cfg.device);
  const probeName = isEspChip ? "调试器" : "J-Link";
  // 只有一颗乐鑫芯片时没有 RTT，默认只看串口；用户选过之后以用户为准。
  const viewMode: ViewMode = viewChoice ?? defaultViewMode(isEspChip, multiDevice);
  const [appOnly, setAppOnly] = useState(false);
  const [deviceFilter, setDeviceFilter] = useState("ALL");
  const [buildResult, setBuildResult] = useState<BuildResult | null>(null);
  const [flashResult, setFlashResult] = useState<FlashResult | null>(null);
  const [diagnosis, setDiagnosis] = useState<TargetDiagnosis | null>(null);
  const [svdPeriphs, setSvdPeriphs] = useState<SvdPeripheralSummary[]>([]);
  const [svdFilter, setSvdFilter] = useState("");
  const [selectedPeriph, setSelectedPeriph] = useState("");
  const [svdRegisters, setSvdRegisters] = useState<DecodedRegisterValue[]>([]);
  const [svdSkipped, setSvdSkipped] = useState<SkippedRegister[]>([]);
  const [svdLoadedFrom, setSvdLoadedFrom] = useState("");

  // Phase 3: Waveform telemetry + Disk replay
  const [plotOpen, setPlotOpen] = useState(false);
  const [telemetrySamples, setTelemetrySamples] = useState<TelemetrySample[]>([]);
  const [telemetryTotalCount, setTelemetryTotalCount] = useState(0);
  const telemetryStreamsRef = useRef<TelemetryStreams>(new Map());

  const clearTelemetry = useCallback(() => {
    setTelemetrySamples([]);
    setTelemetryTotalCount(0);
    telemetryStreamsRef.current.clear();
  }, []);

  const resumeAutoScroll = useCallback(() => {
    logViewRevision.current += 1;
    setHistoryRows(null);
    setAutoScroll(true);
    setAutoScrollPulse((n) => n + 1);
  }, []);

  const replayDialogRef = useRef<HTMLDialogElement>(null);
  const [replayOpen, setReplayOpen] = useState(false);
  const [replaySessions, setReplaySessions] = useState<SessionFileSummary[]>([]);
  const [replayView, setReplayView] = useState<{
    page: SessionReadPage;
    source: string;
    contains: string;
    previousOffsets: number[];
  } | null>(null);
  const [replaySource, setReplaySource] = useState("ALL");
  const [replayContains, setReplayContains] = useState("");
  const [replayLoading, setReplayLoading] = useState(false);
  const [replayError, setReplayError] = useState("");
  const replayRequest = useRef(0);
  const replayPage = replayView?.page;
  const replayFile = replayPage?.file ?? "";
  const replayRows = replayPage?.rows ?? [];
  const replayOffset = replayPage?.offset ?? 0;
  const replayTotal = replayPage?.total_matched ?? 0;
  const replayNextOffset = replayPage?.has_more && replayRows.length > 0
    ? (replayPage.next_offset ?? replayOffset + replayRows.length)
    : null;

  const [busy, setBusy] = useState("");
  const [toasts, setToasts] = useState<ToastNotice[]>([]);
  const toastPopoverRef = useRef<HTMLDivElement>(null);
  const toastTimerRef = useRef<number | null>(null);
  const toastHoldRef = useRef(false);
  const lastToastAtRef = useRef(0);
  const nextToastIdRef = useRef(1);
  const resetLoopNotifiedRef = useRef(false);
  const [resetMode, setResetMode] = useState<ResetMode>("normal");

  const dismissToasts = useCallback(() => {
    if (toastTimerRef.current !== null) {
      window.clearTimeout(toastTimerRef.current);
      toastTimerRef.current = null;
    }
    toastHoldRef.current = false;
    setToasts([]);
  }, []);

  const toastMs = toastDuration(toasts.map((t) => t.kind));
  const armToastTimer = useCallback(() => {
    if (toastTimerRef.current !== null) {
      window.clearTimeout(toastTimerRef.current);
      toastTimerRef.current = null;
    }
    if (toastHoldRef.current) return;
    toastTimerRef.current = window.setTimeout(() => {
      toastTimerRef.current = null;
      setToasts([]);
    }, toastMs);
  }, [toastMs]);

  const pushToast = useCallback(
    (msg: {
      kind: "ok" | "err" | "warn";
      text: string;
      actionLabel?: string;
      onAction?: () => void;
    }) => {
      const text = msg.text.trim();
      if (!text) return;
      const now = Date.now();
      lastToastAtRef.current = now;
      setToasts((prev) => {
        const last = prev[prev.length - 1];
        if (last && last.kind === msg.kind && last.text === text) {
          return [
            ...prev.slice(0, -1),
            { ...last, ts: now, count: last.count + 1 },
          ];
        }
        return [
          ...prev,
          {
            id: nextToastIdRef.current++,
            kind: msg.kind,
            text,
            ts: now,
            count: 1,
            actionLabel: msg.actionLabel,
            onAction: msg.onAction,
          },
        ].slice(-6);
      });
    },
    []
  );

  const setBannerMsg = useCallback(
    (
      msg: {
        kind: "ok" | "err" | "warn";
        text: string;
        actionLabel?: string;
        onAction?: () => void;
      } | null
    ) => {
      if (msg) pushToast(msg);
    },
    [pushToast]
  );

  // Command TX dock & macros
  const [txTarget, setTxTarget] = useState<"rtt" | "uart">("rtt");
  const [txChannel, setTxChannel] = useState(0);
  const [txMode, setTxMode] = useState<"utf8" | "hex">("utf8");
  const [txEnding, setTxEnding] = useState<"lf" | "crlf" | "cr" | "none">("crlf");
  const [txText, setTxText] = useState("");
  const [txHistory, setTxHistory] = useState<string[]>(() => {
    try {
      const saved = localStorage.getItem("tracebench.txHistory");
      return saved ? (JSON.parse(saved) as string[]) : [];
    } catch {
      return [];
    }
  });
  const [txHistIdx, setTxHistIdx] = useState(-1);
  const [macros, setMacros] = useState<MacroChip[]>(() => {
    try {
      const saved = localStorage.getItem("tracebench.macros");
      return saved ? (JSON.parse(saved) as MacroChip[]) : DEFAULT_MACROS;
    } catch {
      return DEFAULT_MACROS;
    }
  });

  // Modal dialogs
  const macroDialogRef = useRef<HTMLDialogElement>(null);
  const [macroLabel, setMacroLabel] = useState("");
  const [macroOpen, setMacroOpen] = useState(false);

  const afterRef = useRef(0);
  const sessionRef = useRef("");

  // Sync <meta name="color-scheme"> and cross-tab storage
  useEffect(() => {
    const meta = document.querySelector<HTMLMetaElement>('meta[name="color-scheme"]');
    if (meta) meta.content = colorScheme;
    try {
      localStorage.setItem("tracebench.colorScheme", colorScheme);
    } catch {}
  }, [colorScheme]);

  useEffect(() => {
    const onStorage = (e: StorageEvent) => {
      if (e.key === "tracebench.colorScheme") {
        const v = e.newValue;
        if (v === "light" || v === "dark" || v === "light dark") setColorScheme(v);
      }
    };
    window.addEventListener("storage", onStorage);
    return () => window.removeEventListener("storage", onStorage);
  }, []);

  // Global Ctrl+F focuses inline Find box in the toolbar
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "f") {
        e.preventDefault();
        findInputRef.current?.focus();
        findInputRef.current?.select();
      } else if (e.key === "Escape" && document.activeElement === findInputRef.current) {
        if (findText) {
          setFindText("");
          setFindCursor(0);
        } else {
          findInputRef.current?.blur();
        }
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [findText]);

  // Native <dialog> open/close sync + fallback light-dismiss
  useEffect(() => {
    const dlg = macroDialogRef.current;
    if (!dlg) return;
    if (macroOpen) {
      if (!dlg.open) dlg.showModal();
    } else if (dlg.open) {
      dlg.close();
    }
  }, [macroOpen]);

  useEffect(() => {
    const dlg = replayDialogRef.current;
    if (!dlg) return;
    if (replayOpen) {
      if (!dlg.open) dlg.showModal();
    } else if (dlg.open) {
      dlg.close();
    }
  }, [replayOpen]);

  useEffect(() => {
    const dlg = replayDialogRef.current;
    if (!dlg) return;
    const onClose = () => {
      replayRequest.current += 1;
      setReplayLoading(false);
      setReplayOpen(false);
    };
    dlg.addEventListener("close", onClose);
    return () => dlg.removeEventListener("close", onClose);
  }, []);

  const ingestTelemetryRows = useCallback((incoming: Row[]) => {
    const added = collectTelemetryRows(incoming, telemetryStreamsRef.current);
    if (added.length > 0) {
      setTelemetrySamples((prev) => [...prev, ...added].slice(-4000));
      setTelemetryTotalCount((c) => c + added.length);
    }
  }, []);

  useEffect(() => {
    const dlg = macroDialogRef.current;
    if (!dlg) return;
    const onClose = () => {
      setMacroOpen(false);
      dlg.returnValue = "";
    };
    dlg.addEventListener("close", onClose);

    if (!("closedBy" in HTMLDialogElement.prototype)) {
      let pressedOutside = false;
      const outside = (e: PointerEvent) => {
        const r = dlg.getBoundingClientRect();
        return e.clientX < r.left || e.clientX > r.right || e.clientY < r.top || e.clientY > r.bottom;
      };
      const onDown = (e: PointerEvent) => {
        pressedOutside = outside(e);
      };
      const onUp = (e: PointerEvent) => {
        if (pressedOutside && outside(e)) dlg.close();
      };
      dlg.addEventListener("pointerdown", onDown);
      dlg.addEventListener("pointerup", onUp);
      return () => {
        dlg.removeEventListener("close", onClose);
        dlg.removeEventListener("pointerdown", onDown);
        dlg.removeEventListener("pointerup", onUp);
      };
    }
    return () => dlg.removeEventListener("close", onClose);
  }, []);

  const refreshStatus = useCallback(async (autoStart = true, refresh = false) => {
    try {
      const rev = configRevRef.current;
      const st = await api.getStatus(autoStart, refresh);
      setDaemonStatus(st);
      setServiceError(null);
      // 没有未保存修改时始终跟随守护进程：编译、AI 工具或其他窗口都可能改动配置。
      const incoming = JSON.stringify(st.config);
      if (
        !dirtyConfigRef.current &&
        configRevRef.current === rev &&
        lastDaemonCfgRef.current !== incoming
      ) {
        lastDaemonCfgRef.current = incoming;
        projectOwnerRef.current = st.config.project_path;
        const ports = st.environment.serial_ports ?? [];
        const autoPort =
          !configLoadedRef.current &&
          !st.config.uart_port &&
          // 多设备时猜错串口会抢走另一个设备的日志。
          (st.devices?.length ?? 0) === 0 &&
          ports.length > 0
            ? (ports.find((p) => p.port !== "COM1")?.port ?? ports[0].port)
            : st.config.uart_port;
        setCfg(autoPort !== st.config.uart_port ? { ...st.config, uart_port: autoPort } : st.config);
      }
      configLoadedRef.current = true;
      return st;
    } catch (e) {
      setServiceError(e instanceof Error ? e.message : String(e));
      if (refresh) {
        setBannerMsg({
          kind: "err",
          text: e instanceof Error ? e.message : "刷新服务状态失败",
        });
      }
      return null;
    }
  }, []);

  // Poll live logs + status OR run local demo stream
  useEffect(() => {
    let alive = true;

    if (mode === "demo") {
      let idx = 1;
      setLiveRows([]);
      setHistoryRows(null);
      clearTelemetry();
      const timer = window.setInterval(() => {
        if (!alive) return;
        let source: Row["source"] = "RTT";
        let text = "";
        if (idx <= DEMO_SAMPLE.length) {
          [source, text] = DEMO_SAMPLE[idx - 1];
        } else {
          const tick = idx - DEMO_SAMPLE.length;
          const phase = tick * 0.35;
          const mod = tick % 4;
          if (mod === 1) {
            const temp = (36.4 + Math.sin(phase * 0.4) * 1.8).toFixed(2);
            const loopUs = Math.round(1000 + Math.sin(phase * 1.3) * 18);
            source = "RTT";
            text = `sensor: imu temp=${temp} C · loop=${loopUs} us`;
          } else if (mod === 2) {
            const actual = Math.round(
              1200 + Math.sin(phase) * 42 * Math.exp(-((tick % 24) * 0.08)) + Math.cos(phase * 1.9) * 9
            );
            source = "RTT";
            text = `pid: setpoint=1200 rpm · actual=${actual} rpm`;
          } else if (mod === 3) {
            const vref = Math.round(3298 + Math.cos(phase * 0.7) * 6);
            const vbat = Math.round(4165 + Math.sin(phase * 0.3) * 24);
            source = "UART";
            text = `adc: vref=${vref} mV · vbat=${vbat} mV`;
          } else {
            source = "UART";
            text =
              tick % 16 === 0
                ? "\x1b[33mWARN uart dma half-transfer watermark reached\x1b[0m"
                : "\x1b[36mAT+TELEM ok · ch0=active\x1b[0m";
          }
        }
        const nextRow: Row = {
          id: idx,
          ts: Date.now(),
          epoch: 1,
          source,
          channel: source === "RTT" ? 0 : undefined,
          channel_name: source === "RTT" ? "Terminal" : undefined,
          text: text.replace(/\x1b\[[0-9;]*m/g, ""),
          raw: text.includes("\x1b") ? text : undefined,
        };
        idx += 1;
        ingestTelemetryRows([nextRow]);
        setLiveRows((prev) => [...prev, nextRow].slice(-RETAIN));
      }, 240);
      return () => {
        alive = false;
        window.clearInterval(timer);
      };
    }

    afterRef.current = 0;
    sessionRef.current = "";
    logViewRevision.current += 1;
    setLiveRows([]);
    setHistoryRows(null);
    clearTelemetry();

    let logTimer: number | undefined;
    let statusTimer: number | undefined;

    const pollLogs = async () => {
      if (!alive) return;
      try {
        const isInitial = !sessionRef.current;
        const page = await api.readLogs(
          afterRef.current,
          true,
          isInitial ? 1000 : 500,
          isInitial ? 1000 : undefined,
          sessionRef.current || undefined
        );
        if (!alive) return;
        if (sessionRef.current && sessionRef.current !== page.session) {
          afterRef.current = 0;
          logViewRevision.current += 1;
          setLiveRows([]);
          setHistoryRows(null);
          clearTelemetry();
        }
        sessionRef.current = page.session;
        const incoming = page.rows.filter((row) => row.id > afterRef.current);
        if (incoming.length > 0) {
          afterRef.current = incoming[incoming.length - 1].id;
          ingestTelemetryRows(incoming);
          setLiveRows((prev) => [...prev, ...incoming].slice(-RETAIN));
        }
      } catch {
        // Silent retry during polling
      } finally {
        if (alive) {
          logTimer = window.setTimeout(() => void pollLogs(), 220);
        }
      }
    };

    const pollStatusLoop = async (initial: boolean) => {
      if (!alive) return;
      const st = await refreshStatus(initial, false);
      if (alive) {
        // 编译/烧录期间加快刷新，进度才跟得上。
        statusTimer = window.setTimeout(() => void pollStatusLoop(false), st?.job ? 350 : 1500);
      }
    };

    void pollStatusLoop(true);
    void pollLogs();

    return () => {
      alive = false;
      if (logTimer !== undefined) window.clearTimeout(logTimer);
      if (statusTimer !== undefined) window.clearTimeout(statusTimer);
    };
  }, [mode, refreshStatus, ingestTelemetryRows, clearTelemetry]);

  // Filtering
  const epochs = useMemo(() => {
    const s = new Set<number>();
    for (const r of rows) s.add(r.epoch ?? 1);
    return Array.from(s).sort((a, b) => a - b);
  }, [rows]);

  const channels = useMemo(() => {
    const m = new Map<number, string>();
    for (const c of daemonStatus?.jlink.up_channels ?? []) {
      m.set(c.index, `${c.name} (${c.mode ?? "SKIP"})`);
    }
    for (const r of rows) {
      if (r.source === "RTT" && r.channel !== undefined && !m.has(r.channel)) {
        m.set(r.channel, r.channel_name ?? `ch${r.channel}`);
      }
    }
    return Array.from(m.entries()).sort((a, b) => a[0] - b[0]);
  }, [rows, daemonStatus]);

  const commonFilter = useMemo(
    () => ({
      channelFilter,
      epochFilter,
      deviceFilter,
      severity,
      query,
      exclude,
      useRegex,
      keepEpochBanners: true,
      hideEmpty,
    }),
    [channelFilter, epochFilter, deviceFilter, severity, query, exclude, useRegex, hideEmpty]
  );

  const displayCustomCount =
    (epochFilter !== "ALL" ? 1 : 0) +
    (deviceFilter !== "ALL" ? 1 : 0) +
    (channelFilter !== "ALL" ? 1 : 0) +
    (severity !== "ALL" ? 1 : 0) +
    (timeMode !== "abs" ? 1 : 0) +
    (!ansiEnabled ? 1 : 0) +
    (newestFirst ? 1 : 0) +
    (!lineWrap ? 1 : 0) +
    (hideEmpty ? 1 : 0) +
    (cfg.rtt_framing === "raw" ? 1 : 0) +
    (cfg.uart_framing === "raw" ? 1 : 0);

  const unifiedFiltered = useMemo(() => {
    if (viewMode === "split") return EMPTY_FILTER_RESULT;
    return filterRows(rows, {
      ...commonFilter,
      sourceFilter: viewMode === "rtt" ? "RTT" : viewMode === "uart" ? "UART" : "ALL",
    });
  }, [rows, commonFilter, viewMode]);

  const rttSplit = useMemo(() => {
    if (viewMode !== "split") return EMPTY_FILTER_RESULT;
    return filterRows(rows, { ...commonFilter, sourceFilter: "RTT", includeSystem: true });
  }, [rows, commonFilter, viewMode]);

  const uartSplit = useMemo(() => {
    if (viewMode !== "split") return EMPTY_FILTER_RESULT;
    return filterRows(rows, { ...commonFilter, sourceFilter: "UART", includeSystem: true });
  }, [rows, commonFilter, viewMode]);

  // Find-in-context against unified visible rows
  const activeSearchRows = useMemo(() => {
    if (viewMode !== "split") return unifiedFiltered.rows;
    // 只在两栏实际可见的行里查找，否则会跳到被过滤掉的行。
    const visible = new Set<number>();
    for (const r of rttSplit.rows) visible.add(r.id);
    for (const r of uartSplit.rows) visible.add(r.id);
    return rows.filter((r) => visible.has(r.id));
  }, [viewMode, unifiedFiltered.rows, rttSplit.rows, uartSplit.rows, rows]);
  const filterError = unifiedFiltered.filterError || rttSplit.filterError;
  const findResult = useMemo(
    () => (findText.trim() ? findMatchIndices(activeSearchRows, findText, useRegex) : EMPTY_FIND),
    [activeSearchRows, findText, useRegex]
  );
  const findMatchSet = useMemo(() => {
    if (findResult.indices.length === 0) return EMPTY_FIND_SET;
    const s = new Set<number>();
    for (const idx of findResult.indices) {
      s.add(activeSearchRows[idx].id);
    }
    return s;
  }, [findResult.indices, activeSearchRows]);

  const activeFindRowId =
    findText.trim().length > 0 && findResult.indices.length > 0
      ? activeSearchRows[
          findResult.indices[((findCursor % findResult.indices.length) + findResult.indices.length) % findResult.indices.length]
        ].id
      : null;

  const stepFind = (delta: number) => {
    if (findResult.indices.length === 0) return;
    setFindCursor((prev) => prev + delta);
  };

  // Actions
  const runAction = async (name: string, fn: () => Promise<void>) => {
    setBusy(name);
    setBannerMsg(null);
    try {
      await fn();
    } catch (e) {
      setBannerMsg({
        kind: "err",
        text: e instanceof Error ? e.message : String(e),
      });
    } finally {
      setBusy("");
    }
  };

  const buildConnectParams = () => {
    const serialNum =
      cfg.probe_serial && /^\d+$/.test(cfg.probe_serial) ? Number(cfg.probe_serial) : null;
    const ports = daemonStatus?.environment.serial_ports ?? [];
    const fallbackPort =
      cfg.uart_port ||
      (multiDevice ? null : ports.find((p) => p.port !== "COM1")?.port ?? ports[0]?.port ?? null);
    return {
      device_name: activeDevice ?? undefined,
      rtt_mode: cfg.rtt_mode,
      probe_backend: cfg.probe_backend || "auto",
      probe_id: cfg.probe_serial || null,
      rtt_framing: cfg.rtt_framing || "line",
      uart_framing: cfg.uart_framing || "line",
      jlink_dir: cfg.jlink_dir,
      serial_number: serialNum,
      device: cfg.device,
      interface: cfg.interface,
      speed_khz: Number(cfg.speed_khz) || 4000,
      rtt_address: cfg.rtt_address,
      rtt_telnet_port: Number(cfg.rtt_telnet_port) || 19021,
      uart_port: fallbackPort,
      uart_baud: Number(cfg.uart_baud) || 115200,
      uart_data_bits: Number(cfg.uart_data_bits) || 8,
      uart_parity: cfg.uart_parity,
      uart_stop_bits: Number(cfg.uart_stop_bits) || 1,
      uart_dtr: cfg.uart_dtr,
      uart_rts: cfg.uart_rts,
      uart_flow_control: cfg.uart_flow_control,
    };
  };

  const handleDeviceAction = async (action: DeviceAction): Promise<boolean> => {
    let done = false;
    await runAction("device", async () => {
      setMode("live");
      await commitConfig();
      switchingDeviceRef.current = true;
      await api.manageDevices(action);
      // 表单、解析结果和寄存器都属于原来的设备。
      configRevRef.current += 1;
      dirtyConfigRef.current = false;
      const st = await api.getStatus(false, false);
      setDaemonStatus(st);
      acceptConfig(st);
      if (action.action !== "rename") {
        setProjectInfo(null);
        setUnifiedProject(null);
        setBuildResult(null);
        setFlashResult(null);
        setDiagnosis(null);
        setSvdPeriphs([]);
        setSvdRegisters([]);
        setSvdSkipped([]);
        setSvdLoadedFrom("");
      }
      if (deviceFilter !== "ALL" && !(st.devices ?? []).some((d) => d.name === deviceFilter)) {
        setDeviceFilter("ALL");
      }
      done = true;
    });
    switchingDeviceRef.current = false;
    return done;
  };

  const handleConnect = () =>
    runAction("connect", async () => {
      setMode("live");
      await commitConfig();
      const st = await api.connect(buildConnectParams());
      setDaemonStatus(st);
      acceptConfig(st);
      if (st.partial_warning) {
        setBannerMsg({ kind: "warn", text: st.partial_warning });
      } else {
        setBannerMsg({
          kind: "ok",
          text: "已连接",
        });
      }
    });

  const handleConnectJlink = () =>
    runAction("connectJlink", async () => {
      setMode("live");
      await commitConfig();
      const st = await api.connectJlink(buildConnectParams());
      setDaemonStatus(st);
      acceptConfig(st);
      setBannerMsg({
        kind: "ok",
        text: `调试器已连接 ${st.jlink.device ?? cfg.device ?? ""}`,
      });
    });

  const handleDisconnectJlink = () =>
    runAction("disconnectJlink", async () => {
      const st = await api.disconnectJlink();
      setDaemonStatus(st);
      setBannerMsg({ kind: "warn", text: `已断开调试器${isEspChip ? "，请复位一次以恢复看门狗" : ""}` });
    });

  const handleConnectUart = () =>
    runAction("connectUart", async () => {
      setMode("live");
      await commitConfig();
      const st = await api.connectUart(buildConnectParams());
      setDaemonStatus(st);
      acceptConfig(st);
      setBannerMsg({
        kind: "ok",
        text: `串口 ${st.uart.port ?? cfg.uart_port ?? ""} 已打开 (${st.uart.baud} ${st.uart.framing})`,
      });
    });

  const handleDisconnectUart = () =>
    runAction("disconnectUart", async () => {
      const st = await api.disconnectUart();
      setDaemonStatus(st);
      setBannerMsg({ kind: "warn", text: "串口已关闭" });
    });

  const handleToggleFraming = async (which: "rtt" | "uart") => {
    const cur = which === "rtt" ? cfg.rtt_framing ?? "line" : cfg.uart_framing ?? "line";
    const next = cur === "raw" ? "line" : "raw";
    const patch = which === "rtt" ? { rtt_framing: next } : { uart_framing: next };
    if (mode !== "live") {
      patchCfg(patch);
    } else {
      await runAction("framing", async () => {
        await api.setFraming(
          which === "rtt" ? next : undefined,
          which === "uart" ? next : undefined
        );
        setCfg((current) => ({ ...current, ...patch }));
        await refreshStatus(false, false);
      });
    }
  };

  const handleLoadEarlierDisk = () =>
    runAction("diskBackfill", async () => {
      const session = sessionRef.current;
      if (mode !== "live" || !session) return;
      const earliest = rows[0]?.id ?? 1;
      if (earliest <= 1) {
        setBannerMsg({ kind: "ok", text: "已在最顶部（第 1 条日志）" });
        return;
      }
      const revision = logViewRevision.current;
      let after = Math.max(0, earliest - 401);
      const older: Row[] = [];
      while (after < earliest - 1) {
        const page = await api.readLogs(after, true, earliest - after - 1, undefined, session);
        if (logViewRevision.current !== revision || page.session !== session) return;
        const chunk = page.rows.filter((row) => row.id > after && row.id < earliest);
        if (!chunk.length) break;
        older.push(...chunk);
        after = chunk[chunk.length - 1].id;
      }
      if (older.length > 0) {
        setHistoryRows([...older, ...rows].slice(0, RETAIN));
        setAutoScroll(false);
        setBannerMsg({
          kind: "ok",
          text: `从磁盘回填 ${older.length} 条更早日志 (#${older[0].id}..#${older[older.length - 1].id})`,
        });
      }
    });

  const loadReplayPage = async (
    file: string,
    offset: number,
    srcFilter = replaySource,
    txtFilter = replayContains,
    previousOffsets: number[] = []
  ) => {
    const request = ++replayRequest.current;
    setReplayLoading(true);
    setReplayError("");
    try {
      const page = await api.readSessionFile(
        file,
        offset,
        300,
        srcFilter === "ALL" ? undefined : srcFilter,
        txtFilter.trim() || undefined
      );
      if (replayRequest.current === request) {
        setReplayView({ page, source: srcFilter, contains: txtFilter, previousOffsets });
      }
    } catch (error) {
      if (replayRequest.current === request) {
        setReplayError(error instanceof Error ? error.message : String(error));
      }
    } finally {
      if (replayRequest.current === request) setReplayLoading(false);
    }
  };

  const openReplayModal = () =>
    runAction("replayOpen", async () => {
      const list = await api.listSessions();
      setReplaySessions(list.sessions);
      setReplayView(null);
      setReplaySource("ALL");
      setReplayContains("");
      setReplayError("");
      setReplayOpen(true);
      if (list.sessions.length > 0) {
        const chosen = list.sessions[0].file;
        await loadReplayPage(chosen, 0, "ALL", "");
      }
    });

  const handleDisconnect = () =>
    runAction("disconnect", async () => {
      const st = await api.disconnect();
      setDaemonStatus(st);
      setBannerMsg({ kind: "warn", text: "已全部断开" });
    });

  // 改完设置自动保存。文本框等失去焦点再存，避免把输到一半的内容存进去。
  const commitRef = useRef(commitConfig);
  commitRef.current = commitConfig;
  // 换工程是确认过的操作，光标还在输入框里也要马上保存，AI 工具才会用新工程。
  const saveNowRef = useRef(false);
  const autoSave = useCallback(async () => {
    if (mode !== "live" || !dirtyConfigRef.current || switchingDeviceRef.current) return;
    try {
      await commitRef.current();
    } catch (e) {
      setBannerMsg({ kind: "err", text: `设置没有保存：${e instanceof Error ? e.message : String(e)}` });
    }
  }, [mode, setBannerMsg]);
  useEffect(() => {
    if (!dirtyConfigRef.current) return;
    const timer = window.setTimeout(() => {
      const el = document.activeElement;
      const typing = el instanceof HTMLInputElement && !["checkbox", "radio", "button"].includes(el.type);
      if (!typing || saveNowRef.current) {
        saveNowRef.current = false;
        void autoSave();
      }
    }, 400);
    return () => window.clearTimeout(timer);
  }, [cfg, autoSave]);

  const applyProject = (path: string, targets: ProjectTargetChoice[], presets: string[] = []) => {
    patchCfg(
      projectPatch(
        cfg,
        projectOwnerRef.current,
        path,
        targets,
        presets,
        toolchainOverride === "custom"
      )
    );
    if (normalizeProjectPath(projectOwnerRef.current) !== normalizeProjectPath(path)) {
      setBuildResult(null);
      setFlashResult(null);
      setSvdPeriphs([]);
      setSvdRegisters([]);
      setSvdSkipped([]);
      setSvdLoadedFrom("");
    }
    projectOwnerRef.current = path;
    saveNowRef.current = true;
  };

  const flashBaseParams = () => ({
    device_name: activeDevice ?? undefined,
    app_only: isEspIdf && appOnly ? true : undefined,
    target_name: cfg.target_name || undefined,
    device: cfg.device || undefined,
    probe_backend: cfg.probe_backend || "auto",
    probe_id: cfg.probe_serial || undefined,
    serial_number:
      cfg.probe_serial && /^\d+$/.test(cfg.probe_serial) ? Number(cfg.probe_serial) : undefined,
    interface: cfg.interface,
    speed_khz: Number(cfg.speed_khz) || 4000,
    jlink_dir: cfg.jlink_dir || undefined,
  });

  const protectionSuffix = (res: FlashResult) =>
    `${res.app_only ? " · 仅程序" : ""}${res.note ? ` · ${res.note}` : ""}${res.protection?.unlocked ? " · 已解除读保护" : ""}${
      res.protection?.locked ? " · 已加读保护，请给目标重新上电" : ""
    }`;

  const fileNameOf = (path: string) => path.split(/[\\/]/).pop() ?? path;

  const handleInspectProject = (overridePath?: string) =>
    runAction("inspect", async () => {
      const targetPath = (overridePath ?? cfg.project_path ?? "").trim();
      if (!targetPath && toolchainOverride !== "custom") {
        throw new Error("请先选择工程文件/目录（支持 Keil / CMake / ESP-IDF / cbuild / IAR / Cargo）");
      }
      const res = await api.inspectProject(
        targetPath,
        toolchainOverride === "auto" ? undefined : toolchainOverride
      );
      if ("project" in res && res.kind === "keil") {
        setProjectInfo(res.project);
        setUnifiedProject(res.unified ?? null);
        applyProject(res.project.project_path, res.project.targets);
        setBannerMsg({
          kind: "ok",
          text: `已打开 Keil 工程，${res.project.targets.length} 个目标`,
        });
      } else if ("unified" in res) {
        setProjectInfo(null);
        setUnifiedProject(res.unified);
        applyProject(res.unified.project_path, res.unified.targets, res.unified.presets);
        const needsChip = res.unified.kind === "esp_idf" && !res.unified.targets[0]?.device;
        setBannerMsg({
          kind: needsChip ? "warn" : "ok",
          text: needsChip
            ? "已识别 ESP-IDF 工程，但它还没有选定芯片。请先在「设备」里填写芯片型号（如 ESP32-S3）再编译"
            : `已打开工程，${res.unified.targets.length} 个目标`,
        });
      }
    });

  const handleBuild = () =>
    runAction("build", async () => {
      await commitConfig();
      const res = await api.buildFirmware({
        device_name: activeDevice ?? undefined,
        project_path: cfg.project_path ?? undefined,
        toolchain: toolchainOverride === "auto" ? undefined : toolchainOverride,
        target_name: cfg.target_name ?? undefined,
        uv4_path: cfg.uv4_path ?? undefined,
        custom_build_cmd: cfg.custom_build_cmd ?? undefined,
      });
      setBuildResult(res);
      // 成功时不打断看日志，失败才把错误列表摆出来。
      if (!res.success) setPanel("project");
      await refreshStatus(false, false);
      setBannerMsg({
        kind: res.success ? (res.artifact_note ? "warn" : "ok") : "err",
        text: res.success
          ? res.artifact_note
            ? `编译成功，但 ${res.artifact_note}`
            : `编译成功 [${res.toolchain ?? ""}] (${res.duration_ms}ms · 0 错误 / ${res.warnings} 警告)`
          : `编译失败 (${res.errors} 错误 / ${res.warnings} 警告)`,
      });
    });

  const handleFlash = () =>
    runAction("flash", async () => {
      setMode("live");
      await commitConfig();
      // 独立固件优先；否则由后台取当前工程自己的产物。
      const res = await api.flashAndRun({
        ...flashBaseParams(),
        firmware_path: cfg.custom_firmware_path || undefined,
        project_path: cfg.project_path || undefined,
      });
      setFlashResult(res);
      await refreshStatus(false, false);
      setBannerMsg({
        kind: res.protection?.locked || res.note ? "warn" : "ok",
        text: `${
          res.skipped_identical
            ? res.protection?.locked
              ? "芯片内容一致"
              : "芯片内容一致，仅复位"
            : "烧录完成"
        } ${fileNameOf(res.firmware_path)} (${res.duration_ms}ms)${
          res.rtt_attached ? " · RTT 已挂载" : ""
        }${protectionSuffix(res)}`,
      });
    });

  const handleBuildAndFlash = () =>
    runAction("bf", async () => {
      await commitConfig();
      const b = await api.buildFirmware({
        device_name: activeDevice ?? undefined,
        project_path: cfg.project_path ?? undefined,
        toolchain: toolchainOverride === "auto" ? undefined : toolchainOverride,
        target_name: cfg.target_name ?? undefined,
        uv4_path: cfg.uv4_path ?? undefined,
        custom_build_cmd: cfg.custom_build_cmd ?? undefined,
      });
      setBuildResult(b);
      if (!b.success) {
        setPanel("project");
        throw new Error(`编译失败 (${b.errors} 错误)，已终止烧录`);
      }
      if (!b.firmware_path) {
        throw new Error(`编译成功，但未烧录：${b.artifact_note ?? "没有找到固件产物"}`);
      }
      const f = await api.flashAndRun({
        ...flashBaseParams(),
        firmware_path: b.firmware_path,
        elf_path: b.axf_path || undefined,
        map_path: b.map_path || undefined,
        project_path: b.project_path || undefined,
        target_name: b.target_name || undefined,
        device: cfg.device || b.device || undefined,
      });
      setFlashResult(f);
      await refreshStatus(false, false);
      setBannerMsg({
        kind: f.protection?.locked || f.note ? "warn" : "ok",
        text:
          (f.skipped_identical
            ? `编译 (${b.duration_ms}ms) 完成，芯片内容一致`
            : `编译 (${b.duration_ms}ms) + 烧录 (${f.bytes_written}B) 完成`) + protectionSuffix(f),
      });
    });

  const handleDiagnose = () =>
    runAction("diagnose", async () => {
      setDebugTab("diagnose");
      setPanel("debug");
      const d = await api.diagnoseTarget();
      setDiagnosis(d);
      setBannerMsg({
        kind: d.active_exception ? "warn" : "ok",
        text: d.active_exception
          ? `程序出错 ${d.active_exception}${d.kept_halted_on_fault ? "，芯片停在出错处" : ""}`
          : "已读取，程序没有异常",
      });
    });

  const handleSendPayload = async (
    target: "rtt" | "uart",
    payloadMode: "utf8" | "hex",
    ending: "lf" | "crlf" | "cr" | "none",
    rawPayload: string,
    recordHistory = true
  ) => {
    const trimmed = rawPayload.trim();
    if (!trimmed) return;
    try {
      await api.sendInput({
        target,
        channel: target === "rtt" ? txChannel : undefined,
        text: payloadMode === "utf8" ? rawPayload : undefined,
        hex: payloadMode === "hex" ? trimmed : undefined,
        line_ending: payloadMode === "utf8" ? ending : undefined,
      });
      if (recordHistory) {
        const nextHist = [trimmed, ...txHistory.filter((h) => h !== trimmed)].slice(0, 30);
        setTxHistory(nextHist);
        setTxHistIdx(-1);
        try {
          localStorage.setItem("tracebench.txHistory", JSON.stringify(nextHist));
        } catch {}
      }
    } catch (e) {
      setBannerMsg({
        kind: "err",
        text: e instanceof Error ? e.message : "发送指令失败",
      });
    }
  };

  const handleTxSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    if (!txText.trim()) return;
    const content = txText;
    setTxText("");
    void handleSendPayload(txTarget, txMode, txEnding, content, true);
  };

  const handleTxKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    if (e.key === "Enter" && !e.shiftKey) {
      e.preventDefault();
      if (e.nativeEvent.isComposing || e.keyCode === 229) return;
      e.currentTarget.form?.requestSubmit();
    } else if (e.key === "ArrowUp") {
      if (txHistory.length === 0) return;
      e.preventDefault();
      const idx = Math.min(txHistIdx + 1, txHistory.length - 1);
      setTxHistIdx(idx);
      setTxText(txHistory[idx]);
    } else if (e.key === "ArrowDown") {
      if (txHistIdx <= 0) {
        setTxHistIdx(-1);
        setTxText("");
      } else {
        const idx = txHistIdx - 1;
        setTxHistIdx(idx);
        setTxText(txHistory[idx]);
      }
    }
  };

  const handleSaveMacro = (e: React.FormEvent) => {
    e.preventDefault();
    const payload = txText.trim();
    const label = (macroLabel.trim() || payload).slice(0, 24);
    if (!payload) {
      setMacroOpen(false);
      return;
    }
    const next: MacroChip[] = [
      ...macros,
      {
        id: `m-${Date.now()}`,
        label,
        target: txTarget,
        mode: txMode,
        ending: txEnding,
        payload,
      },
    ];
    setMacros(next);
    try {
      localStorage.setItem("tracebench.macros", JSON.stringify(next));
    } catch {}
    setMacroLabel("");
    setMacroOpen(false);
  };

  const deleteMacro = (id: string) => {
    const next = macros.filter((m) => m.id !== id);
    setMacros(next);
    try {
      localStorage.setItem("tracebench.macros", JSON.stringify(next));
    } catch {}
  };

  const pickAndApply = async (
    kind: "uvprojx" | "project" | "project_dir" | "firmware" | "uv4" | "jlink_dir" | "svd"
  ) => {
    const picked = await api.pickPath(kind);
    if (!picked) return;
    if (kind === "uvprojx" || kind === "project" || kind === "project_dir") {
      // 解析成功才换工程，失败时保留原来的设置。
      await handleInspectProject(picked);
    } else if (kind === "uv4") {
      patchCfg({ uv4_path: picked });
    } else if (kind === "jlink_dir") {
      patchCfg({ jlink_dir: picked });
    } else if (kind === "firmware") {
      patchCfg({ custom_firmware_path: picked });
    } else if (kind === "svd") {
      patchCfg({ svd_path: picked });
    }
  };

  const jlinkDot = daemonStatus?.jlink.rtt_active
    ? "ok"
    : daemonStatus?.jlink.connected
      ? // ESP32 没有 RTT，接上就算就绪。
        isEsp(daemonStatus.jlink.device)
        ? "ok"
        : "warn"
      : daemonStatus?.jlink.last_error
        ? "err"
        : "";
  const uartDot = daemonStatus?.uart.connected
    ? "ok"
    : daemonStatus?.uart.active
      ? "warn"
      : daemonStatus?.uart.last_error
        ? "err"
        : "";

  const toggleUartLine = async (which: "dtr" | "rts") => {
    const curDtr = daemonStatus?.uart.dtr ?? cfg.uart_dtr;
    const curRts = daemonStatus?.uart.rts ?? cfg.uart_rts;
    const nextDtr = which === "dtr" ? !curDtr : curDtr;
    const nextRts = which === "rts" ? !curRts : curRts;
    if (!daemonStatus?.uart.connected) {
      patchCfg({ uart_dtr: nextDtr, uart_rts: nextRts });
    } else {
      setCfg((prev) => ({ ...prev, uart_dtr: nextDtr, uart_rts: nextRts }));
      await api.setUartLines(nextDtr, nextRts);
      await refreshStatus(false, false);
    }
  };

  const update = useUpdate();
  useEffect(() => {
    const active = Boolean(daemonStatus?.session.reset_loop_detected);
    const loopDevice = daemonStatus?.session.reset_loop_devices?.find(Boolean);
    if (active && !resetLoopNotifiedRef.current) {
      resetLoopNotifiedRef.current = true;
      pushToast({
        kind: "err",
        text: `${loopDevice ? `「${loopDevice}」` : "设备"}在 60 秒内反复自行重启，可能是看门狗复位或程序崩溃`,
        // 诊断只能看探针连着的那颗芯片。
        ...(!loopDevice || (loopDevice === activeDevice && daemonStatus?.probe_device === loopDevice)
          ? { actionLabel: "看现场", onAction: () => void handleDiagnose() }
          : {}),
      });
    } else if (!active) {
      resetLoopNotifiedRef.current = false;
    }
  }, [daemonStatus?.session.reset_loop_detected, pushToast]);

  const writeError = daemonStatus?.session.write_error;
  useEffect(() => {
    if (writeError) {
      pushToast({ kind: "err", text: `日志写入磁盘失败：${writeError}。当前日志只保留在内存中` });
    }
  }, [writeError, pushToast]);

  // 调试按钮只对探针连着的设备有效；ESP32 平时只开串口，需要时再接上调试器。
  const coreDebugHint = coreDebugBlocked({
    esp: isEspChip,
    probeConnected: Boolean(daemonStatus?.jlink.connected),
    multiDevice,
    probeDevice: daemonStatus?.probe_device,
    activeDevice,
  });
  const coreDebugOff = Boolean(coreDebugHint);
  const logDevices = useMemo(
    () => (multiDevice ? devicesInRows(rows, devices.map((d) => d.name)) : []),
    [rows, multiDevice, daemonStatus?.devices]
  );
  const uartOpen = Boolean(daemonStatus?.uart.active);
  const rttOpen = Boolean(daemonStatus?.jlink.rtt_active || daemonStatus?.telnet?.active);
  useEffect(() => {
    setTxTarget((cur) => defaultTxTarget(cur, rttOpen, uartOpen));
  }, [rttOpen, uartOpen]);

  const clearLogs = () => {
    logViewRevision.current += 1;
    setLiveRows([]);
    setHistoryRows(null);
    clearTelemetry();
    if (daemonStatus?.session.session === sessionRef.current) {
      afterRef.current = Math.max(afterRef.current, daemonStatus.session.last);
    }
  };

  const isProbeRs = daemonStatus?.active_backend === "probe_rs";
  const effectiveResetMode: ResetMode = isProbeRs ? "normal" : resetMode;
  const job = daemonStatus?.job;
  const jobText = job
    ? `${job.stage}${typeof job.percent === "number" ? ` ${job.percent}%` : ""}…`
    : null;

  useEffect(() => {
    const el = toastPopoverRef.current;
    const shouldShow = toasts.length > 0 && !macroOpen && !replayOpen;
    if (el) {
      try {
        if (shouldShow) {
          if (!el.matches(":popover-open")) el.showPopover();
        } else if (el.matches(":popover-open")) {
          el.hidePopover();
        }
      } catch {}
    }
    if (shouldShow) {
      armToastTimer();
    } else if (toastTimerRef.current !== null) {
      window.clearTimeout(toastTimerRef.current);
      toastTimerRef.current = null;
    }
    return () => {
      if (toastTimerRef.current !== null) {
        window.clearTimeout(toastTimerRef.current);
        toastTimerRef.current = null;
      }
    };
  }, [toasts, macroOpen, replayOpen, armToastTimer]);

  useEffect(() => {
    if (toasts.length === 0) return;
    const onDocPointerDown = (e: PointerEvent) => {
      if (Date.now() - lastToastAtRef.current < 150) return;
      const target = e.target as Node | null;
      if (!target || toastPopoverRef.current?.contains(target)) return;
      if (
        target instanceof Element &&
        target.closest("button, a, input, select, textarea, summary, [role='tab'], [role='dialog']")
      ) {
        return;
      }
      dismissToasts();
    };
    document.addEventListener("pointerdown", onDocPointerDown, true);
    return () => document.removeEventListener("pointerdown", onDocPointerDown, true);
  }, [toasts.length, dismissToasts]);

  /** 本界面或 AI 工具正在编译、烧录、连接。 */
  const working = Boolean(busy) || Boolean(job);

  return {
    mode, setMode, colorScheme, setColorScheme,
    panel, setPanel, debugTab, setDebugTab, settings, setSettings,
    daemonStatus, serviceError, refreshStatus, cfg, patchCfg, autoSave,
    devices, multiDevice, activeDevice, isEspIdf, isEspChip, isProbeRs, toolchainOverride,
    busy, working, job, jobText, runAction, pushToast, update,
    // 连接
    jlinkDot, uartDot, handleConnect, handleDisconnect, handleConnectJlink, handleDisconnectJlink,
    handleConnectUart, handleDisconnectUart, handleDeviceAction, toggleUartLine, pickAndApply,
    // 工程
    projectInfo, unifiedProject, handleInspectProject, appOnly, setAppOnly,
    handleBuild, handleFlash, handleBuildAndFlash, buildResult, flashResult,
    // 调试
    resetMode, setResetMode, effectiveResetMode, coreDebugHint, coreDebugOff, handleDiagnose, diagnosis,
    svdPeriphs, setSvdPeriphs, svdFilter, setSvdFilter, selectedPeriph, setSelectedPeriph,
    svdRegisters, setSvdRegisters, svdSkipped, setSvdSkipped, svdLoadedFrom, setSvdLoadedFrom,
    // 日志
    rows, historyRows, viewMode, setViewMode, timeMode, setTimeMode, channelFilter, setChannelFilter,
    epochFilter, setEpochFilter, deviceFilter, setDeviceFilter, severity, setSeverity, query, setQuery,
    exclude, setExclude, useRegex, setUseRegex, ansiEnabled, setAnsiEnabled, newestFirst, setNewestFirst,
    autoScroll, setAutoScroll, autoScrollPulse, resumeAutoScroll, lineWrap, setLineWrap, hideEmpty, setHideEmpty,
    findText, setFindText, findCursor, setFindCursor, findInputRef, findResult, findMatchSet, activeFindRowId, stepFind,
    epochs, channels, logDevices, displayCustomCount, unifiedFiltered, rttSplit, uartSplit, filterError,
    handleToggleFraming, handleLoadEarlierDisk, clearLogs,
    plotOpen, setPlotOpen, telemetrySamples, telemetryTotalCount, clearTelemetry,
    // 录制回放
    replayDialogRef, setReplayOpen, replaySessions, replayView, replaySource, setReplaySource,
    replayContains, setReplayContains, replayLoading, replayError, replayFile, replayRows, replayOffset,
    replayTotal, replayNextOffset, loadReplayPage, openReplayModal,
    // 发送
    txTarget, setTxTarget, txChannel, setTxChannel, txMode, setTxMode, txEnding, setTxEnding, txText, setTxText,
    handleTxSubmit, handleTxKeyDown, handleSendPayload, macros, deleteMacro, macroDialogRef, macroLabel,
    setMacroLabel, setMacroOpen, handleSaveMacro,
    // 通知
    toasts, toastPopoverRef, toastTimerRef, toastHoldRef, armToastTimer, dismissToasts,
  };
}

export type Workbench = ReturnType<typeof useWorkbench>;
