import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { createRoot } from "react-dom/client";
import { api, isDesktop, setRequestDevice } from "./api";
import { DeviceManager, DeviceTabs } from "./DevicePanel";
import { UpdateCard, useUpdate } from "./UpdatePanel";
import { coreDebugBlocked, devicesInRows, isEsp, sameDevice, type DeviceAction } from "./devices";
import { BoardPresets, SerialPortPicker } from "./ConnectionSettings";
import {
  DEFAULT_MACROS,
  filterRows,
  findMatchIndices,
  formatClock,
  formatDeltaMs,
  formatLogCopyLine,
  formatRowBadgeLabel,
  formatRowDisplayText,
  isEpochBanner,
  levelOf,
  parseAnsiSegments,
  rowDirection,
  rowTransport,
  type MacroChip,
  type TimeMode,
  type ViewMode,
} from "./logUtils";
import "./style.css";
import { WaveformDock } from "./WaveformDock";
import {
  collectTelemetryRows,
  type TelemetrySample,
  type TelemetryStreams,
} from "./plotUtils";
import type {
  AppConfig,
  BuildResult,
  DaemonStatus,
  DecodedRegisterValue,
  FlashResult,
  KeilProjectInfo,
  ResolvedLocation,
  Row,
  SessionFileSummary,
  SessionReadPage,
  SkippedRegister,
  SvdPeripheralSummary,
  TargetDiagnosis,
  UnifiedProjectInfo,
} from "./types";
import {
  mcpCommandPath,
  normalizeProjectPath,
  projectPatch,
  type ProjectTargetChoice,
} from "./projectConfig";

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

type ColorSchemePref = "dark" | "light" | "light dark";
type InspectorTab = "diagnose" | "build" | "svd" | "bench";
type ResetMode = "normal" | "core" | "pin";

async function copyTextSafe(text: string): Promise<boolean> {
  if (!text) return false;
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    const previousFocus = document.activeElement as HTMLElement | null;
    const field = document.createElement("textarea");
    field.value = text;
    field.setAttribute("readonly", "");
    field.style.cssText = "position:fixed;inset-block-start:0;opacity:0";
    document.body.append(field);
    field.select();
    try {
      return document.execCommand("copy");
    } catch {
      return false;
    } finally {
      field.remove();
      previousFocus?.focus({ preventScroll: true });
    }
  }
}

function CopyButton({
  label,
  ariaLabel,
  getText,
  className = "btn xs",
}: {
  label: string;
  ariaLabel: string;
  getText: () => string;
  className?: string;
}) {
  const [state, setState] = useState<"idle" | "copied" | "failed">("idle");
  const timerRef = useRef<number | null>(null);

  useEffect(
    () => () => {
      if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    },
    []
  );

  const handleClick = async () => {
    if (timerRef.current !== null) window.clearTimeout(timerRef.current);
    const ok = await copyTextSafe(getText());
    setState(ok ? "copied" : "failed");
    timerRef.current = window.setTimeout(() => setState("idle"), 1800);
  };

  return (
    <span className="copy-wrap">
      <button
        type="button"
        className={`${className} copy-btn`}
        aria-label={ariaLabel}
        data-copied={state === "copied" ? "" : undefined}
        data-failed={state === "failed" ? "" : undefined}
        onClick={() => void handleClick()}
      >
        {label}
      </button>
      <span className="copy-tip" role="status">
        {state === "copied" ? "已复制" : state === "failed" ? "复制失败" : ""}
      </span>
    </span>
  );
}

function AnsiText({ text, enabled }: { text: string; enabled: boolean }) {
  if (!enabled || !text.includes("\x1b")) {
    return <>{text}</>;
  }
  const segs = parseAnsiSegments(text);
  return (
    <>
      {segs.map((seg, i) => {
        const cls: string[] = [];
        if (seg.fg) cls.push(`ansi-fg-${seg.fg}`);
        if (seg.bg) cls.push(`ansi-bg-${seg.bg}`);
        if (seg.bold) cls.push("ansi-bold");
        if (seg.dim) cls.push("ansi-dim");
        if (cls.length === 0) return <React.Fragment key={i}>{seg.text}</React.Fragment>;
        return (
          <span key={i} className={cls.join(" ")}>
            {seg.text}
          </span>
        );
      })}
    </>
  );
}

function formatLoc(loc: ResolvedLocation | null | undefined): string {
  if (!loc) return "—";
  const fn = loc.function ? `${loc.function} ` : "";
  const file = loc.file ? `${loc.file}:${loc.line ?? "?"}` : loc.address;
  return `${fn}(${file})`;
}

function buildAiCrashMarkdown(
  diag: TargetDiagnosis,
  status: DaemonStatus | null
): string {
  const lines = [
    `## ProbeDock Target Diagnosis (${diag.arch_family})`,
    `- Device: ${status?.jlink.device ?? status?.config.device ?? "unknown"}`,
    `- State: halted=${diag.halted}, active_exception=${diag.active_exception ?? "None (Thread Mode)"}`,
    `- PC: ${formatLoc(diag.pc_location)}`,
    `- LR: ${formatLoc(diag.lr_location)}`,
  ];
  if (diag.fault_hints.length) {
    lines.push("### Fault Hints");
    diag.fault_hints.forEach((h) => lines.push(`- ${h}`));
  }
  if (diag.exception_frame) {
    lines.push("### Stacked Exception Frame");
    Object.entries(diag.exception_frame).forEach(([k, v]) => lines.push(`- ${k}: ${v}`));
    if (diag.exception_pc_location) {
      lines.push(`- Faulting PC: ${formatLoc(diag.exception_pc_location)}`);
    }
    if (diag.exception_lr_location) {
      lines.push(`- Faulting LR: ${formatLoc(diag.exception_lr_location)}`);
    }
  }
  if (diag.stack_backtrace.length) {
    lines.push("### Stack Backtrace");
    diag.stack_backtrace.forEach((f) => lines.push(`- ${f.slot}: ${formatLoc(f.location)}`));
  }
  return lines.join("\n");
}

function RowTagBadges({ row }: { row: Row }) {
  const dir = rowDirection(row);
  const srcLower = rowTransport(row).toLowerCase();
  const srcLabel = formatRowBadgeLabel(row);
  return (
    <span className="row-tags">
      {row.device && <span className="device-badge">{row.device}</span>}
      <span className={`src-badge ${srcLower}`}>{srcLabel}</span>
      {dir && (
        <span
          className={`dir-badge ${dir}`}
          title={dir === "tx" ? "上位机发送给设备 (TX)" : "从设备接收 (RX)"}
        >
          {dir === "tx" ? "↗ 发送" : "↙ 接收"}
        </span>
      )}
    </span>
  );
}

const EMPTY_ROWS: Row[] = [];
const EMPTY_FILTER_RESULT = { rows: EMPTY_ROWS, filterError: "" };
const EMPTY_FIND = { indices: [] as number[], error: "" };
const EMPTY_FIND_SET = new Set<number>();

function estimateLogRowHeight(row: Row, wrapLines: boolean, msgCols: number): number {
  if (isEpochBanner(row)) return 34;
  if (!wrapLines) return 20;
  const text = formatRowDisplayText(row);
  if (!text) return 20;
  let lines = 1;
  if (text.length > msgCols || text.includes("\n")) {
    const segs = text.split("\n");
    lines = 0;
    for (let i = 0; i < segs.length; i++) {
      lines += Math.max(1, Math.ceil((segs[i].length || 1) / msgCols));
    }
  }
  return lines * 18 + 2;
}

const MemoLogRow = React.memo(function MemoLogRow({
  row,
  prevTs,
  timeMode,
  ansiEnabled,
  isFind,
  isActiveFind,
  registerNode,
}: {
  row: Row;
  prevTs: number | null;
  timeMode: TimeMode;
  ansiEnabled: boolean;
  isFind: boolean;
  isActiveFind: boolean;
  registerNode: (id: number, el: HTMLDivElement | null) => void;
}) {
  const refCb = useCallback(
    (el: HTMLDivElement | null) => {
      registerNode(row.id, el);
    },
    [registerNode, row.id]
  );

  if (isEpochBanner(row)) {
    return (
      <div ref={refCb} data-row-id={row.id} className="epoch-divider">
        <span>{formatClock(row.ts)}</span>
        <span>{row.device ? `${row.device} · ` : ""}{row.text}</span>
      </div>
    );
  }

  const dir = rowDirection(row);
  const sev = levelOf(row);
  const rowCls = [
    "log-row",
    dir === "tx" ? "is-tx" : dir === "rx" ? "is-rx" : "",
    sev === "ERROR" ? "is-err" : sev === "WARN" ? "is-warn" : "",
    isFind ? "is-find" : "",
    isActiveFind ? "is-find-active" : "",
  ]
    .filter(Boolean)
    .join(" ");

  const deltaStr = formatDeltaMs(row.ts, prevTs);
  const timeLabel =
    timeMode === "abs"
      ? formatClock(row.ts)
      : timeMode === "delta"
        ? deltaStr
        : `${formatClock(row.ts)} (${deltaStr})`;
  const displayText =
    ansiEnabled && row.raw
      ? formatRowDisplayText(row, row.raw)
      : formatRowDisplayText(row);

  return (
    <div ref={refCb} data-row-id={row.id} className={rowCls}>
      <span className="ts-col">{timeLabel}</span>
      <RowTagBadges row={row} />
      <span className="msg-col">
        <AnsiText text={displayText} enabled={ansiEnabled} />
      </span>
    </div>
  );
});

const LogStreamPane = React.memo(function LogStreamPane({
  title,
  badgeClass,
  rows,
  timeMode,
  ansiEnabled,
  newestFirst,
  autoScroll,
  autoScrollPulse = 0,
  onResumeAutoScroll,
  activeFindRowId,
  findMatchSet,
  emptyHint,
  headerExtra,
  wrapLines = true,
}: {
  title: string;
  badgeClass: string;
  rows: Row[];
  timeMode: TimeMode;
  ansiEnabled: boolean;
  newestFirst: boolean;
  autoScroll: boolean;
  autoScrollPulse?: number;
  onResumeAutoScroll?: () => void;
  activeFindRowId: number | null;
  findMatchSet: Set<number>;
  emptyHint: string;
  headerExtra?: React.ReactNode;
  wrapLines?: boolean;
}) {
  const scrollerRef = useRef<HTMLDivElement>(null);
  const programmaticScrollRef = useRef(false);
  const scrollRafRef = useRef<number | null>(null);
  const heightCacheRef = useRef<Map<number, number>>(new Map());
  const mountedNodesRef = useRef<Map<number, HTMLDivElement>>(new Map());
  const [userScrolledAway, setUserScrolledAway] = useState(false);
  const [viewportSize, setViewportSize] = useState({ w: 600, h: 420 });
  const [scrollTopView, setScrollTopView] = useState(0);
  const [measureVersion, setMeasureVersion] = useState(0);
  const stickEdgeRef = useRef(autoScroll);
  stickEdgeRef.current = autoScroll && !userScrolledAway;

  const registerNode = useCallback((id: number, el: HTMLDivElement | null) => {
    if (el) {
      mountedNodesRef.current.set(id, el);
    } else {
      mountedNodesRef.current.delete(id);
    }
  }, []);

  const ordered = useMemo(
    () => (newestFirst ? [...rows].reverse() : rows),
    [rows, newestFirst]
  );

  // Drop cached heights when switching wrap mode or clearing rows so stale measurements never linger.
  useEffect(() => {
    heightCacheRef.current.clear();
  }, [wrapLines]);

  const msgCols = Math.max(24, Math.floor((viewportSize.w - 245) / 7.25));

  const { offsets, totalHeight } = useMemo(() => {
    const n = ordered.length;
    const arr = new Float64Array(n + 1);
    const cache = heightCacheRef.current;
    for (let i = 0; i < n; i++) {
      const r = ordered[i];
      const h = cache.get(r.id) ?? estimateLogRowHeight(r, wrapLines, msgCols);
      arr[i + 1] = arr[i] + h;
    }
    return { offsets: arr, totalHeight: arr[n] };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [ordered, wrapLines, msgCols, measureVersion]);

  const orderedRef = useRef(ordered);
  orderedRef.current = ordered;
  const offsetsRef = useRef(offsets);
  offsetsRef.current = offsets;
  const viewportHRef = useRef(viewportSize.h);
  viewportHRef.current = viewportSize.h;

  const [startIdx, endIdx] = useMemo<[number, number]>(() => {
    const n = ordered.length;
    if (n === 0) return [0, -1];
    const overscan = 320;
    const sticking = autoScroll && !userScrolledAway;
    let viewTop = Math.max(0, scrollTopView - overscan);
    let viewBot = scrollTopView + viewportSize.h + overscan;
    if (sticking) {
      if (newestFirst) {
        viewTop = 0;
        viewBot = viewportSize.h + overscan;
      } else {
        viewTop = Math.max(0, totalHeight - viewportSize.h - overscan);
        viewBot = totalHeight;
      }
    }

    let lo = 0;
    let hi = n - 1;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (offsets[mid + 1] < viewTop) lo = mid + 1;
      else hi = mid;
    }
    const start = lo;

    let rLo = start;
    let rHi = n - 1;
    while (rLo < rHi) {
      const mid = (rLo + rHi + 1) >>> 1;
      if (offsets[mid] <= viewBot) rLo = mid;
      else rHi = mid - 1;
    }
    const end = Math.min(n - 1, Math.max(start, rLo), start + 180);
    return [start, end];
  }, [ordered.length, offsets, totalHeight, scrollTopView, viewportSize.h, autoScroll, userScrolledAway, newestFirst]);

  const latestRowId =
    ordered.length === 0 ? 0 : ordered[newestFirst ? 0 : ordered.length - 1].id;
  const firstRowId = ordered.length === 0 ? 0 : ordered[0].id;

  const scrollToEdge = useCallback(() => {
    const el = scrollerRef.current;
    if (!el) return;
    programmaticScrollRef.current = true;
    const targetTop = newestFirst ? 0 : el.scrollHeight;
    el.scrollTop = targetTop;
    requestAnimationFrame(() => {
      if (scrollerRef.current) {
        scrollerRef.current.scrollTop = newestFirst ? 0 : scrollerRef.current.scrollHeight;
      }
      requestAnimationFrame(() => {
        programmaticScrollRef.current = false;
      });
    });
  }, [newestFirst]);

  useEffect(() => {
    if (!autoScroll && scrollerRef.current) {
      setScrollTopView(scrollerRef.current.scrollTop);
    }
  }, [autoScroll]);

  const checkStickiness = () => {
    const el = scrollerRef.current;
    if (!el) return;
    if (programmaticScrollRef.current) return;
    const topNow = el.scrollTop;
    const away = newestFirst
      ? topNow > 32
      : el.scrollHeight - (topNow + el.clientHeight) > 32;
    setUserScrolledAway(away);
    if (scrollRafRef.current === null) {
      scrollRafRef.current = requestAnimationFrame(() => {
        scrollRafRef.current = null;
        if (scrollerRef.current) {
          setScrollTopView(scrollerRef.current.scrollTop);
        }
      });
    }
  };

  useLayoutEffect(() => {
    let changed = false;
    const cache = heightCacheRef.current;
    mountedNodesRef.current.forEach((node, id) => {
      const h = node.offsetHeight;
      if (h > 0 && cache.get(id) !== h) {
        cache.set(id, h);
        changed = true;
      }
    });
    if (cache.size > 6000) {
      const keep = new Set(ordered.map((r) => r.id));
      for (const k of cache.keys()) {
        if (!keep.has(k)) cache.delete(k);
      }
    }
    if (changed) {
      setMeasureVersion((v) => v + 1);
    }
    if (autoScroll && !userScrolledAway) {
      scrollToEdge();
    }
  }, [ordered, startIdx, endIdx, latestRowId, firstRowId, autoScroll, userScrolledAway, scrollToEdge]);

  useEffect(() => {
    if (autoScrollPulse === 0) return;
    setUserScrolledAway(false);
    scrollToEdge();
  }, [autoScrollPulse, scrollToEdge]);

  useEffect(() => {
    const el = scrollerRef.current;
    if (!el) return;
    setViewportSize({
      w: Math.max(240, el.clientWidth),
      h: Math.max(120, el.clientHeight),
    });
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver((entries) => {
      const rect = entries[0]?.contentRect;
      if (!rect) return;
      const nw = Math.max(240, Math.round(rect.width));
      const nh = Math.max(120, Math.round(rect.height));
      setViewportSize((cur) =>
        Math.abs(cur.w - nw) > 4 || Math.abs(cur.h - nh) > 4 ? { w: nw, h: nh } : cur
      );
      if (stickEdgeRef.current) {
        scrollToEdge();
      }
    });
    ro.observe(el);
    return () => {
      ro.disconnect();
      if (scrollRafRef.current !== null) cancelAnimationFrame(scrollRafRef.current);
    };
  }, [scrollToEdge]);

  useEffect(() => {
    if (activeFindRowId === null || !scrollerRef.current) return;
    const idx = orderedRef.current.findIndex((r) => r.id === activeFindRowId);
    if (idx >= 0) {
      const target = Math.max(0, offsetsRef.current[idx] - viewportHRef.current * 0.4);
      scrollerRef.current.scrollTop = target;
      setScrollTopView(target);
      requestAnimationFrame(() => {
        const hit = scrollerRef.current?.querySelector<HTMLElement>(
          `[data-row-id="${activeFindRowId}"]`
        );
        hit?.scrollIntoView({ block: "center" });
      });
    }
  }, [activeFindRowId]);

  const jumpToEdge = () => {
    setUserScrolledAway(false);
    setScrollTopView(newestFirst ? 0 : totalHeight);
    onResumeAutoScroll?.();
    scrollToEdge();
  };

  const topSpacerH = ordered.length > 0 ? offsets[startIdx] : 0;
  const botSpacerH =
    ordered.length > 0 && endIdx >= startIdx ? Math.max(0, totalHeight - offsets[endIdx + 1]) : 0;
  const visibleItems: React.ReactNode[] = [];
  for (let i = startIdx; i <= endIdx; i++) {
    const row = ordered[i];
    visibleItems.push(
      <MemoLogRow
        key={row.id}
        row={row}
        prevTs={i > 0 ? ordered[i - 1].ts : null}
        timeMode={timeMode}
        ansiEnabled={ansiEnabled}
        isFind={findMatchSet.has(row.id)}
        isActiveFind={activeFindRowId === row.id}
        registerNode={registerNode}
      />
    );
  }

  return (
    <section className={`stream-pane ${wrapLines ? "" : "nowrap"}`} aria-label={title}>
      <div className="pane-header">
        <div className="toolbar-row">
          <span className={`src-badge ${badgeClass}`}>{title}</span>
          <span className="hint-line">{rows.length} 行</span>
        </div>
        <div className="toolbar-row">
          {headerExtra}
          <CopyButton
            label="复制本栏"
            ariaLabel={`复制${title}可见日志`}
            getText={() => ordered.map((r) => formatLogCopyLine(r)).join("\n")}
          />
        </div>
      </div>

      <div
        ref={scrollerRef}
        className="log-scroller"
        tabIndex={0}
        onScroll={checkStickiness}
      >
        {ordered.length === 0 ? (
          <div style={{ padding: "24px 16px", color: "var(--text-dim)" }}>{emptyHint}</div>
        ) : (
          <>
            {topSpacerH > 0 && <div style={{ height: `${topSpacerH}px` }} aria-hidden="true" />}
            {visibleItems}
            {botSpacerH > 0 && <div style={{ height: `${botSpacerH}px` }} aria-hidden="true" />}
          </>
        )}

        {userScrolledAway && (
          <button type="button" className="jump-latest" onClick={jumpToEdge}>
            {newestFirst ? "↑ 回到顶部最新" : "↓ 跳到底部最新"}
          </button>
        )}
      </div>
    </section>
  );
});

interface ToastNotice {
  id: number;
  kind: "ok" | "err" | "warn";
  text: string;
  ts: number;
  count: number;
  actionLabel?: string;
  onAction?: () => void;
}

function App() {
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

  const [leftOpen, setLeftOpen] = useState(false);
  const [rightOpen, setRightOpen] = useState(false);
  const [inspectorTab, setInspectorTab] = useState<InspectorTab>("diagnose");
  const leftDrawerRef = useRef<HTMLElement>(null);
  const rightDrawerRef = useRef<HTMLElement>(null);
  const leftToggleRef = useRef<HTMLButtonElement>(null);
  const rightToggleRef = useRef<HTMLButtonElement>(null);

  const [liveRows, setLiveRows] = useState<Row[]>([]);
  const [historyRows, setHistoryRows] = useState<Row[] | null>(null);
  const logViewRevision = useRef(0);
  const rows = historyRows ?? liveRows;
  const [viewMode, setViewMode] = useState<ViewMode>("split");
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
  const [actionBarOpen, setActionBarOpen] = useState(true);

  const [findText, setFindText] = useState("");
  const [findCursor, setFindCursor] = useState(0);
  const findInputRef = useRef<HTMLInputElement>(null);

  const [daemonStatus, setDaemonStatus] = useState<DaemonStatus | null>(null);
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
  const commitConfig = async () => {
    if (!dirtyConfigRef.current) return;
    const rev = configRevRef.current;
    const res = await api.saveConfig(cfg);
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

  const armToastTimer = useCallback(() => {
    if (toastTimerRef.current !== null) {
      window.clearTimeout(toastTimerRef.current);
      toastTimerRef.current = null;
    }
    if (toastHoldRef.current) return;
    toastTimerRef.current = window.setTimeout(() => {
      toastTimerRef.current = null;
      setToasts([]);
    }, 3000);
  }, []);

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
          text: `硬件连接已更新 (后端: ${st.active_backend ?? cfg.probe_backend ?? "auto"})`,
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
        text: `调试探针已连接 (${st.jlink.device ?? cfg.device ?? "Target"} · ${
          st.active_backend ?? cfg.probe_backend ?? "auto"
        })`,
      });
    });

  const handleDisconnectJlink = () =>
    runAction("disconnectJlink", async () => {
      const st = await api.disconnectJlink();
      setDaemonStatus(st);
      setBannerMsg({ kind: "warn", text: `已断开${isEspChip ? "调试器，请复位一次以恢复看门狗" : " J-Link / RTT 链路"}` });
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
      setBannerMsg({ kind: "warn", text: "已关闭串口 UART" });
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
      setBannerMsg({ kind: "warn", text: "已断开全部硬件链路" });
    });

  const handleSaveConfig = () =>
    runAction("saveCfg", async () => {
      dirtyConfigRef.current = true;
      await commitConfig();
      setBannerMsg({ kind: "ok", text: `配置已保存至 ${daemonStatus?.config_path ?? "本机"}` });
      await refreshStatus(false, false);
    });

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
        setInspectorTab("build");
        setBannerMsg({
          kind: "ok",
          text: `已解析 Keil 工程 (${res.project.targets.length} 个 Target)`,
        });
      } else if ("unified" in res) {
        setProjectInfo(null);
        setUnifiedProject(res.unified);
        applyProject(res.unified.project_path, res.unified.targets, res.unified.presets);
        setInspectorTab("build");
        const needsChip = res.unified.kind === "esp_idf" && !res.unified.targets[0]?.device;
        setBannerMsg({
          kind: needsChip ? "warn" : "ok",
          text: needsChip
            ? "已识别 ESP-IDF 工程，但它还没有选定芯片。请先填写「目标 MCU 型号」（如 ESP32-S3）再编译"
            : `已解析 [${res.unified.kind}] 工程 (${res.unified.targets.length} 个目标)`,
        });
      }
    });

  const handleBuild = () =>
    runAction("build", async () => {
      setInspectorTab("build");
      setRightOpen(true);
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
      setInspectorTab("build");
      setRightOpen(true);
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
      setInspectorTab("diagnose");
      setRightOpen(true);
      const d = await api.diagnoseTarget();
      setDiagnosis(d);
      setBannerMsg({
        kind: d.active_exception ? "warn" : "ok",
        text: d.active_exception
          ? `检测到异常 ${d.active_exception}${d.kept_halted_on_fault ? "（已保持 Halt）" : ""}`
          : "CPU 核心现场已读取",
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
      patchCfg({ project_path: picked });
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

  const mcpJsonSnippet = useMemo(() => {
    return JSON.stringify(
      {
        mcpServers: {
          probedock: {
            command: mcpCommandPath(daemonStatus?.exe_path),
            args: ["--mcp"],
          },
        },
      },
      null,
      2
    );
  }, [daemonStatus?.exe_path]);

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
  const showUpdate = () => {
    setLeftOpen(true);
    requestAnimationFrame(() => document.getElementById("update-card")?.scrollIntoView({ block: "end" }));
  };

  const closeLeft = useCallback((restoreFocus = false) => {
    setLeftOpen(false);
    if (restoreFocus) requestAnimationFrame(() => leftToggleRef.current?.focus());
  }, []);

  const closeRight = useCallback((restoreFocus = false) => {
    setRightOpen(false);
    if (restoreFocus) requestAnimationFrame(() => rightToggleRef.current?.focus());
  }, []);

  useEffect(() => {
    if (!leftOpen && !rightOpen) return;
    const onPointerDown = (e: PointerEvent) => {
      if (macroOpen || replayOpen) return;
      const target = e.target as Node | null;
      if (!target) return;
      if (
        leftOpen &&
        !leftDrawerRef.current?.contains(target) &&
        !leftToggleRef.current?.contains(target)
      ) {
        setLeftOpen(false);
      }
      const opensRight =
        target instanceof Element && Boolean(target.closest("[data-opens-right]"));
      if (
        rightOpen &&
        !opensRight &&
        !rightDrawerRef.current?.contains(target) &&
        !rightToggleRef.current?.contains(target)
      ) {
        setRightOpen(false);
      }
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (
        e.key === "Escape" &&
        !macroOpen &&
        !replayOpen &&
        document.activeElement !== findInputRef.current
      ) {
        if (leftOpen) closeLeft(true);
        if (rightOpen) closeRight(true);
      }
    };
    document.addEventListener("pointerdown", onPointerDown, true);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown, true);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [leftOpen, rightOpen, macroOpen, replayOpen, closeLeft, closeRight]);

  useEffect(() => {
    const active = Boolean(daemonStatus?.session.reset_loop_detected);
    const loopDevice = daemonStatus?.session.reset_loop_devices?.find(Boolean);
    if (active && !resetLoopNotifiedRef.current) {
      resetLoopNotifiedRef.current = true;
      pushToast({
        kind: "err",
        text: `⚠ ${loopDevice ? `「${loopDevice}」` : "设备"}在 60 秒内反复自行重启（疑似看门狗 / HardFault）`,
        // 诊断只能看探针连着的那颗芯片。
        ...(!loopDevice || (loopDevice === activeDevice && daemonStatus?.probe_device === loopDevice)
          ? { actionLabel: "抓现场", onAction: () => void handleDiagnose() }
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

  return (
    <div className="cockpit-shell">
      {/* Zone 1: Top Hardware & Closed-Loop Command Bars */}
      <div className="header-stack">
        <header className="topbar">
          <div className="topbar-group">
            <button
              ref={leftToggleRef}
              type="button"
              className={`btn xs ${leftOpen ? "active" : ""}`}
              aria-pressed={leftOpen}
              aria-expanded={leftOpen}
              aria-controls="left-config-drawer"
              onClick={() => setLeftOpen((v) => !v)}
              title="打开/收起硬件与工程参数面板"
            >
              ☰ 硬件
            </button>

            {update.info?.release && (
              <button type="button" className="btn xs primary" onClick={showUpdate} title="查看更新内容并安装">
                新版本 {update.info.release.version}
              </button>
            )}

            <DeviceTabs
              devices={devices}
              disabled={Boolean(busy)}
              onSwitch={(name) => void handleDeviceAction({ action: "switch", name })}
            />

            <div
              className="hw-pill-group"
              title={daemonStatus?.jlink.last_error ?? "SEGGER J-Link / probe-rs 调试通道"}
            >
              <span className={`dot ${jlinkDot}`} />
              <span className="hw-label">
                {daemonStatus?.jlink.rtt_active
                  ? `RTT · ${daemonStatus.jlink.device ?? cfg.device ?? "Target"}${
                      daemonStatus.jlink.serial_number
                        ? ` (#${daemonStatus.jlink.serial_number})`
                        : ""
                    }`
                  : daemonStatus?.jlink.connected
                    ? `${isEsp(daemonStatus.jlink.device) ? "调试器" : "J-Link"} 已连 (${daemonStatus.jlink.device ?? "待发现 RTT"})`
                    : (daemonStatus?.probes.length ?? 0) > 0
                      ? `探针就绪 (${daemonStatus!.probes.length})`
                      : `${probeName} 未接入`}
              </span>
              {daemonStatus?.jlink.connected || daemonStatus?.jlink.rtt_active ? (
                <button
                  type="button"
                  className="btn xs"
                  disabled={Boolean(busy)}
                  onClick={() => void handleDisconnectJlink()}
                  title={`仅断开 ${probeName}，不影响串口`}
                >
                  {busy === "disconnectJlink" ? "断开中…" : "断开"}
                </button>
              ) : (
                <button
                  type="button"
                  className="btn xs primary"
                  disabled={Boolean(busy)}
                  onClick={() => void handleConnectJlink()}
                >
                  {busy === "connectJlink" ? "连接中…" : `连接${isEspChip ? "" : " "}${probeName}`}
                </button>
              )}
            </div>

            <div className="hw-pill-group" title={daemonStatus?.uart.last_error ?? "独立串口 UART"}>
              <span className={`dot ${uartDot}`} />
              <select
                className="compact-select xs hw-port-select"
                aria-label="顶部快捷选择串口"
                value={cfg.uart_port ?? ""}
                disabled={Boolean(busy) || Boolean(daemonStatus?.uart.connected)}
                onChange={(e) => patchCfg({ uart_port: e.target.value || null })}
              >
                {(() => {
                  const ports = daemonStatus?.environment.serial_ports ?? [];
                  const savedMissing =
                    cfg.uart_port && !ports.some((p) => p.port === cfg.uart_port);
                  if (ports.length === 0 && !savedMissing) {
                    return <option value="">无可用串口</option>;
                  }
                  return (
                    <>
                      {!cfg.uart_port && <option value="">选择串口</option>}
                      {savedMissing && (
                        <option value={cfg.uart_port!}>{cfg.uart_port} (当前保存)</option>
                      )}
                      {ports.map((p) => (
                        <option key={p.port} value={p.port}>
                          {p.port}
                          {p.description ? ` · ${p.description}` : ""}
                        </option>
                      ))}
                    </>
                  );
                })()}
              </select>
              {daemonStatus?.uart.connected || daemonStatus?.uart.active ? (
                <button
                  type="button"
                  className="btn xs"
                  disabled={Boolean(busy)}
                  onClick={() => void handleDisconnectUart()}
                  title="仅关闭串口 UART"
                >
                  {busy === "disconnectUart" ? "关闭中…" : "关闭"}
                </button>
              ) : (
                <button
                  type="button"
                  className="btn xs primary"
                  disabled={Boolean(busy)}
                  onClick={() => void handleConnectUart()}
                >
                  {busy === "connectUart" ? "打开中…" : "打开串口"}
                </button>
              )}
            </div>

            {daemonStatus?.jlink.rtt_active || daemonStatus?.uart.active ? (
              <button
                type="button"
                className="btn xs danger"
                disabled={Boolean(busy)}
                onClick={() => void handleDisconnect()}
                title="同时断开 J-Link 与串口"
              >
                全部断开
              </button>
            ) : (
              <button
                type="button"
                className="btn xs"
                disabled={Boolean(busy)}
                onClick={() => void handleConnect()}
                title="尝试同时连接 J-Link 与当前串口"
              >
                {busy === "connect" ? "全连中…" : "一键全连"}
              </button>
            )}
          </div>

          <div className="topbar-group right">
            <span className="status-pill mono">
              Epoch #{daemonStatus?.session.epoch ?? 1}
            </span>
            <button
              type="button"
              className="btn xs"
              onClick={() =>
                void runAction("epoch", async () => {
                  await api.markSession("manual");
                  await refreshStatus(false, false);
                })
              }
            >
              + Epoch
            </button>
            <button
              type="button"
              className="btn xs"
              aria-pressed={mode === "demo"}
              onClick={() => setMode((m) => (m === "live" ? "demo" : "live"))}
              title="切换本地模拟数据流"
            >
              Demo 预览
            </button>
            <select
              className="compact-select xs"
              aria-label="界面主题色彩"
              value={colorScheme}
              onChange={(e) => setColorScheme(e.target.value as ColorSchemePref)}
            >
              <option value="dark">暗色工作台</option>
              <option value="light">亮色模式</option>
              <option value="light dark">跟随系统</option>
            </select>
            <button
              type="button"
              className="btn xs"
              aria-pressed={actionBarOpen}
              aria-expanded={actionBarOpen}
              onClick={() => setActionBarOpen((v) => !v)}
              title="展开/收起编译与硬件调试动作栏"
            >
              调试条 <span aria-hidden="true">{actionBarOpen ? "▴" : "▾"}</span>
            </button>
            <button
              ref={rightToggleRef}
              type="button"
              className={`btn xs ${rightOpen ? "active" : ""}`}
              aria-pressed={rightOpen}
              aria-expanded={rightOpen}
              aria-controls="right-inspector-drawer"
              onClick={() => setRightOpen((v) => !v)}
              title="打开/收起检查器面板"
            >
              检查器
            </button>
          </div>
        </header>

        {actionBarOpen && (
          <div className="actionbar" role="toolbar" aria-label="编译与硬件调试动作">
            <div className="topbar-group">
              <div className="topbar-group" role="group" aria-label="固件编译与烧录">
                <button
                  type="button"
                  data-opens-right="1"
                  className="btn xs"
                  disabled={Boolean(busy)}
                  onClick={() => void handleBuild()}
                >
                  {busy === "build" ? (jobText ?? "编译中…") : "编译 Build"}
                </button>
                <button
                  type="button"
                  className="btn xs primary"
                  disabled={Boolean(busy)}
                  onClick={() => void handleFlash()}
                >
                  {busy === "flash"
                    ? (jobText ?? "烧录中…")
                    : cfg.auto_lock_protection && !isEspIdf
                      ? "烧录并加锁"
                      : "烧录并运行"}
                </button>
                <button
                  type="button"
                  data-opens-right="1"
                  className="btn xs"
                  disabled={Boolean(busy)}
                  onClick={() => void handleBuildAndFlash()}
                >
                  {busy === "bf"
                    ? (jobText ?? "执行闭环…")
                    : cfg.auto_lock_protection && !isEspIdf
                      ? "编译+烧录+加锁"
                      : "编译+烧录"}
                </button>
                {isEspIdf && (
                  <label
                    className="inline-check"
                    title="只更新程序，速度更快。改过分区表、引导程序，或随固件烧录的图片、字库后，请取消勾选全部烧录一次。"
                  >
                    <input
                      type="checkbox"
                      checked={appOnly}
                      onChange={(e) => setAppOnly(e.target.checked)}
                    />
                    仅程序
                  </label>
                )}
              </div>

              <span className="divider-v" role="separator" aria-orientation="vertical" />

              <div className="topbar-group" role="group" aria-label="内核控制与现场诊断">
                {!isEspIdf && <select
                  className="compact-select xs"
                  aria-label="复位方式"
                  title={isProbeRs ? "probe-rs 后端仅支持 Normal 复位" : undefined}
                  value={effectiveResetMode}
                  onChange={(e) => setResetMode(e.target.value as ResetMode)}
                >
                  <option value="normal">Normal 复位</option>
                  <option value="core" disabled={isProbeRs}>Core 软复位</option>
                  <option value="pin" disabled={isProbeRs}>NRST 引脚</option>
                </select>}
                <button
                  type="button"
                  className="btn xs"
                  disabled={Boolean(busy)}
                  onClick={() =>
                    void runAction("reset", async () => {
                      await api.targetControl("reset", effectiveResetMode);
                    })
                  }
                >
                  复位
                </button>
                <button
                  type="button"
                  className="btn xs"
                  disabled={coreDebugOff}
                  title={coreDebugHint}
                  onClick={() =>
                    void runAction("halt", async () => {
                      await api.targetControl("halt");
                    })
                  }
                >
                  暂停 Halt
                </button>
                <button
                  type="button"
                  className="btn xs"
                  disabled={coreDebugOff}
                  title={coreDebugHint}
                  onClick={() =>
                    void runAction("go", async () => {
                      await api.targetControl("go");
                    })
                  }
                >
                  运行 Go
                </button>
                <button
                  type="button"
                  data-opens-right="1"
                  className="btn xs"
                  disabled={Boolean(busy) || coreDebugOff}
                  title={coreDebugHint}
                  onClick={() => void handleDiagnose()}
                >
                  {busy === "diagnose" ? "抓取现场…" : "Fault 诊断"}
                </button>
              </div>
            </div>
          </div>
        )}
      </div>

      <div className="workspace-body">
        {(leftOpen || rightOpen) && <div className="drawer-scrim" aria-hidden="true" />}

        {/* Zone 2: Slide-Over Left Hardware & Project Drawer */}
        {leftOpen && (
          <aside
            id="left-config-drawer"
            ref={leftDrawerRef}
            className="left-drawer"
            role="dialog"
            aria-label="硬件与工程配置"
          >
            <div className="drawer-head">
              <span className="card-title">硬件与工程配置</span>
              <button
                type="button"
                className="btn xs"
                onClick={() => closeLeft(true)}
                title="点击外部窗口或按 Esc 自动收起"
              >
                ✕ 收起
              </button>
            </div>
            <div className="drawer-scroll">
            {mode === "live" && (
              <DeviceManager
                config={cfg}
                devices={devices}
                disabled={Boolean(busy)}
                onAction={handleDeviceAction}
              />
            )}
            <BoardPresets config={cfg} apply={patchCfg} disabled={Boolean(busy)} />
            <section className="drawer-card">
              <div className="card-head">
                <span className="card-title">调试探针与芯片</span>
                <div className="toolbar-row">
                  <button
                    type="button"
                    className="btn xs"
                    onClick={() => void refreshStatus(true, true)}
                  >
                    刷新扫描
                  </button>
                  {daemonStatus?.jlink.connected || daemonStatus?.jlink.rtt_active ? (
                    <button
                      type="button"
                      className="btn xs danger"
                      disabled={Boolean(busy)}
                      onClick={() => void handleDisconnectJlink()}
                    >
                      断开 {probeName}
                    </button>
                  ) : (
                    <button
                      type="button"
                      className="btn xs primary"
                      disabled={Boolean(busy)}
                      onClick={() => void handleConnectJlink()}
                    >
                      连接 {probeName}
                    </button>
                  )}
                </div>
              </div>

              <div className="hint-line">
                {daemonStatus?.environment.jlink.found
                  ? `J-Link DLL: ${daemonStatus.environment.jlink.version ?? "已就绪"} (${
                      daemonStatus.environment.jlink.source ?? ""
                    })`
                  : "未自动发现 JLink_x64.dll，可切换 probe-rs 或手动指定目录"}
              </div>

              <div className="field">
                <label htmlFor="cfg-backend">探针后端引擎</label>
                <select
                  id="cfg-backend"
                  className="select-input"
                  value={cfg.probe_backend ?? "auto"}
                  onChange={(e) => patchCfg({ probe_backend: e.target.value })}
                >
                  <option value="auto">自动（优先 J-Link DLL，次选 probe-rs）</option>
                  <option value="jlink_dll">SEGGER J-Link DLL 直连</option>
                  <option value="probe_rs">probe-rs（ST-Link / CMSIS-DAP / RISC-V / ESP32）</option>
                </select>
              </div>

              <div className="field">
                <label htmlFor="cfg-probe">在线硬件探针</label>
                <select
                  id="cfg-probe"
                  className="select-input"
                  value={cfg.probe_serial ?? ""}
                  onChange={(e) => {
                    const val = e.target.value || null;
                    const chosen = (daemonStatus?.probes ?? []).find(
                      (p) => (p.serial_number || p.id) === val || p.id === val
                    );
                    patchCfg({
                      probe_serial: val,
                      ...(chosen ? { probe_backend: chosen.backend } : {}),
                    });
                  }}
                >
                  <option value="">自动选择首个可用探针</option>
                  {(daemonStatus?.probes ?? []).map((p) => {
                    const optVal = p.backend === "jlink_dll" && p.serial_number ? p.serial_number : p.id;
                    const tag = p.backend === "probe_rs" ? "probe-rs" : "DLL";
                    return (
                      <option key={p.id} value={optVal}>
                        [{tag}] {p.product} · {p.serial_number ?? p.id} ({p.connection})
                      </option>
                    );
                  })}
                </select>
              </div>

              {(daemonStatus?.environment.usb_probes ?? []).map((u, idx) => (
                <div key={`${u.hardware_id}-${idx}`} className={`usb-diag-pill ${u.health}`}>
                  <strong>
                    {u.name} (VID:{u.vid}
                    {u.pid ? ` PID:${u.pid}` : ""}) · {u.driver_service ?? "未绑定驱动"}
                  </strong>
                  <span className="hint-line">{u.hint}</span>
                </div>
              ))}

              {daemonStatus &&
                (daemonStatus.probes?.length ?? 0) === 0 &&
                (daemonStatus.environment.usb_probes?.length ?? 0) === 0 && (
                  <div className="usb-diag-pill warn">
                    <strong>未探测到已插入的 USB 调试器</strong>
                    <span className="hint-line">
                      请检查 J-Link USB 数据线/供电并点“刷新扫描”；下方串口仍可独立打开。
                    </span>
                  </div>
                )}

              <div className="field">
                <label htmlFor="cfg-device">目标 MCU 型号</label>
                <input
                  id="cfg-device"
                  className="text-input mono"
                  placeholder="如 STM32F407ZGT6 / ESP32-S3"
                  value={cfg.device ?? ""}
                  onChange={(e) => patchCfg({ device: e.target.value || null })}
                />
                {isEspChip && (
                  <div className="hint-line">
                    平时只开串口即可。需要断点、读变量时再连接调试器：S3 / C3 / C5 / C6 / H2 / P4 用芯片自带的 USB 口，
                    ESP32 / S2 / C2 需外接 JTAG。接口会自动选 JTAG，下面的接口和 RTT 设置不用改。连接期间看门狗会关闭，崩溃时停在出错处而不重启。
                  </div>
                )}
              </div>

              <div className="grid-3">
                <div className="field">
                  <label htmlFor="cfg-iface">接口</label>
                  <select
                    id="cfg-iface"
                    className="select-input"
                    value={cfg.interface}
                    onChange={(e) => patchCfg({ interface: e.target.value })}
                  >
                    <option value="SWD">SWD</option>
                    <option value="JTAG">JTAG</option>
                  </select>
                </div>
                <div className="field">
                  <label htmlFor="cfg-speed">速度 kHz</label>
                  <input
                    id="cfg-speed"
                    type="number"
                    className="text-input mono"
                    value={cfg.speed_khz}
                    onChange={(e) => patchCfg({ speed_khz: Number(e.target.value) || 4000 })}
                  />
                </div>
                <div className="field">
                  <label htmlFor="cfg-rtt-mode">RTT 模式</label>
                  <select
                    id="cfg-rtt-mode"
                    className="select-input"
                    value={cfg.rtt_mode}
                    onChange={(e) => patchCfg({ rtt_mode: e.target.value })}
                  >
                    <option value="direct">直连</option>
                    <option value="telnet">Telnet</option>
                    <option value="off">关闭</option>
                  </select>
                </div>
              </div>

              <div className="grid-2">
                <div className="field">
                  <label htmlFor="cfg-rtt-addr">_SEGGER_RTT 地址</label>
                  <input
                    id="cfg-rtt-addr"
                    className="text-input mono"
                    placeholder="自动从 ELF 解析"
                    value={cfg.rtt_address ?? ""}
                    onChange={(e) => patchCfg({ rtt_address: e.target.value || null })}
                  />
                </div>
                <div className="field">
                  <label htmlFor="cfg-telnet">Telnet 端口</label>
                  <input
                    id="cfg-telnet"
                    type="number"
                    className="text-input mono"
                    value={cfg.rtt_telnet_port}
                    onChange={(e) => patchCfg({ rtt_telnet_port: Number(e.target.value) || 19021 })}
                  />
                </div>
              </div>

              <div className="field">
                <label htmlFor="cfg-jdir">J-Link 安装目录 (可选覆盖)</label>
                <div className="input-row">
                  <input
                    id="cfg-jdir"
                    className="text-input mono"
                    placeholder={daemonStatus?.environment.jlink.dir ?? "自动探测"}
                    value={cfg.jlink_dir ?? ""}
                    onChange={(e) => patchCfg({ jlink_dir: e.target.value || null })}
                  />
                  {isDesktop() && (
                    <button
                      type="button"
                      className="btn xs"
                      onClick={() => void pickAndApply("jlink_dir")}
                    >
                      选择
                    </button>
                  )}
                </div>
              </div>
            </section>

            <section className="drawer-card">
              <div className="card-head">
                <span className="card-title">串口 UART 与硬件流控</span>
                <div className="toolbar-row">
                  <button
                    type="button"
                    className={`btn xs ${
                      (daemonStatus?.uart.dtr ?? cfg.uart_dtr) ? "active" : ""
                    }`}
                    onClick={() => void toggleUartLine("dtr")}
                  >
                    DTR
                  </button>
                  <button
                    type="button"
                    className={`btn xs ${
                      (daemonStatus?.uart.rts ?? cfg.uart_rts) ? "active" : ""
                    }`}
                    onClick={() => void toggleUartLine("rts")}
                  >
                    RTS
                  </button>
                  {daemonStatus?.uart.connected || daemonStatus?.uart.active ? (
                    <button
                      type="button"
                      className="btn xs danger"
                      disabled={Boolean(busy)}
                      onClick={() => void handleDisconnectUart()}
                    >
                      关闭串口
                    </button>
                  ) : (
                    <button
                      type="button"
                      className="btn xs primary"
                      disabled={Boolean(busy)}
                      onClick={() => void handleConnectUart()}
                    >
                      打开串口
                    </button>
                  )}
                </div>
              </div>

              {leftOpen && (
                <SerialPortPicker
                  value={cfg.uart_port}
                  selectPort={(port) => patchCfg({ uart_port: port })}
                  live={mode === "live" && daemonStatus !== null}
                  fallback={daemonStatus?.environment.serial_ports ?? []}
                />
              )}

              <div className="grid-2">
                <div className="field">
                  <label htmlFor="cfg-baud">波特率</label>
                  <input
                    id="cfg-baud"
                    type="number"
                    className="text-input mono"
                    list="baud-presets"
                    value={cfg.uart_baud}
                    onChange={(e) => patchCfg({ uart_baud: Number(e.target.value) || 115200 })}
                  />
                  <datalist id="baud-presets">
                    <option value="9600" />
                    <option value="57600" />
                    <option value="115200" />
                    <option value="460800" />
                    <option value="921600" />
                    <option value="1500000" />
                    <option value="2000000" />
                  </datalist>
                </div>
                <div className="field">
                  <label htmlFor="cfg-fc">硬件流控</label>
                  <select
                    id="cfg-fc"
                    className="select-input"
                    value={cfg.uart_flow_control}
                    onChange={(e) => patchCfg({ uart_flow_control: e.target.value })}
                  >
                    <option value="none">无 (None)</option>
                    <option value="rtscts">RTS/CTS</option>
                  </select>
                </div>
              </div>

              <div className="grid-3">
                <div className="field">
                  <label htmlFor="cfg-db">数据位</label>
                  <select
                    id="cfg-db"
                    className="select-input"
                    value={cfg.uart_data_bits}
                    onChange={(e) => patchCfg({ uart_data_bits: Number(e.target.value) })}
                  >
                    <option value={8}>8</option>
                    <option value={7}>7</option>
                  </select>
                </div>
                <div className="field">
                  <label htmlFor="cfg-par">校验</label>
                  <select
                    id="cfg-par"
                    className="select-input"
                    value={cfg.uart_parity}
                    onChange={(e) => patchCfg({ uart_parity: e.target.value })}
                  >
                    <option value="N">None</option>
                    <option value="E">Even</option>
                    <option value="O">Odd</option>
                  </select>
                </div>
                <div className="field">
                  <label htmlFor="cfg-sb">停止位</label>
                  <select
                    id="cfg-sb"
                    className="select-input"
                    value={cfg.uart_stop_bits}
                    onChange={(e) => patchCfg({ uart_stop_bits: Number(e.target.value) })}
                  >
                    <option value={1}>1</option>
                    <option value={2}>2</option>
                  </select>
                </div>
              </div>

              <button
                type="button"
                className="btn xs"
                onClick={() =>
                  void runAction("rtsReset", async () => {
                    await api.targetControl("uart_rts_reset");
                  })
                }
              >
                RTS 脉冲复位 (100ms)
              </button>
            </section>

            <section className="drawer-card">
              <div className="card-head">
                <span className="card-title">多工具链工程 & 固件 / SVD</span>
                <button type="button" className="btn xs" onClick={() => void handleSaveConfig()}>
                  保存配置
                </button>
              </div>

              <div className="field">
                <label htmlFor="cfg-toolchain">构建工具链</label>
                <select
                  id="cfg-toolchain"
                  className="select-input"
                  value={toolchainOverride}
                  onChange={(e) => patchCfg({ toolchain: e.target.value === "auto" ? null : e.target.value })}
                >
                  <option value="auto">自动识别（Keil / CMake / ESP-IDF / cbuild / IAR / Cargo）</option>
                  <option value="keil">Keil MDK (.uvprojx)</option>
                  <option value="keil_uvmpw">Keil 多工程 (.uvmpw)</option>
                  <option value="cmake">CMake + Ninja / ARM-GCC</option>
                  <option value="esp_idf">ESP-IDF (ESP32 / S3 / C3…)</option>
                  <option value="cbuild">CMSIS-Toolbox (.csolution.yml)</option>
                  <option value="iar">IAR EWARM (.ewp / .eww)</option>
                  <option value="cargo">Rust Embedded (Cargo.toml)</option>
                  <option value="custom">自定义 Shell 命令</option>
                </select>
              </div>

              <div className="field">
                <label htmlFor="cfg-proj">工程文件或根目录</label>
                <div className="input-row">
                  <input
                    id="cfg-proj"
                    className="text-input mono"
                    placeholder=".uvprojx / CMakeLists.txt / Cargo.toml / 目录…"
                    value={cfg.project_path ?? ""}
                    onChange={(e) => patchCfg({ project_path: e.target.value || null })}
                  />
                  {isDesktop() && (
                    <>
                      <button
                        type="button"
                        className="btn xs"
                        onClick={() => void pickAndApply("project")}
                      >
                        文件
                      </button>
                      <button
                        type="button"
                        className="btn xs"
                        onClick={() => void pickAndApply("project_dir")}
                      >
                        目录
                      </button>
                    </>
                  )}
                  <button
                    type="button"
                    className="btn xs"
                    onClick={() => void handleInspectProject()}
                  >
                    解析
                  </button>
                </div>
              </div>

              {isEspIdf && (
                <div className="grid-2">
                  <div className="field">
                    <label htmlFor="cfg-idf">ESP-IDF 目录</label>
                    <input
                      id="cfg-idf"
                      className="text-input mono"
                      placeholder="留空自动查找"
                      value={cfg.idf_path ?? ""}
                      onChange={(e) => patchCfg({ idf_path: e.target.value || null })}
                    />
                  </div>
                  <div className="field">
                    <label htmlFor="cfg-flash-baud">烧录波特率</label>
                    <select
                      id="cfg-flash-baud"
                      className="select-input"
                      value={cfg.flash_baud ?? 460800}
                      onChange={(e) => patchCfg({ flash_baud: Number(e.target.value) })}
                    >
                      {Array.from(new Set([115200, 460800, 921600, cfg.flash_baud ?? 460800])).map((b) => (
                        <option key={b} value={b}>{b}</option>
                      ))}
                    </select>
                  </div>
                </div>
              )}

              {toolchainOverride === "custom" && (
                <div className="field">
                  <label htmlFor="cfg-custom-cmd">自定义编译命令</label>
                  <input
                    id="cfg-custom-cmd"
                    className="text-input mono"
                    placeholder="例如: make -j8 或 west build"
                    value={cfg.custom_build_cmd ?? ""}
                    onChange={(e) => patchCfg({ custom_build_cmd: e.target.value || null })}
                  />
                </div>
              )}

              {projectInfo && projectInfo.targets.length > 0 && (
                <div className="field">
                  <label htmlFor="cfg-target">Keil Target</label>
                  <select
                    id="cfg-target"
                    className="select-input"
                    value={cfg.target_name ?? projectInfo.targets[0].name}
                    onChange={(e) => {
                      const chosen = projectInfo.targets.find((t) => t.name === e.target.value);
                      patchCfg({
                        target_name: e.target.value,
                        device: chosen?.device || cfg.device,
                        rtt_address: null,
                      });
                    }}
                  >
                    {projectInfo.targets.map((t) => (
                      <option key={t.name} value={t.name}>
                        {t.name} ({t.device})
                      </option>
                    ))}
                  </select>
                </div>
              )}

              {!projectInfo && unifiedProject && unifiedProject.targets.length > 0 && (
                <div className="field">
                  <label htmlFor="cfg-unified-target">
                    目标 ({unifiedProject.kind.toUpperCase()})
                  </label>
                  <select
                    id="cfg-unified-target"
                    className="select-input"
                    value={cfg.target_name ?? unifiedProject.targets[0].name}
                    onChange={(e) => {
                      const chosen = unifiedProject.targets.find((t) => t.name === e.target.value);
                      patchCfg({
                        target_name: e.target.value,
                        device: chosen?.device || cfg.device,
                        rtt_address: null,
                      });
                    }}
                  >
                    {unifiedProject.targets.map((t) => (
                      <option key={t.name} value={t.name}>
                        {t.name}
                        {t.device ? ` (${t.device})` : ""}
                      </option>
                    ))}
                  </select>
                </div>
              )}

              <div className="field">
                <label htmlFor="cfg-uv4">UV4.exe 路径</label>
                <div className="input-row">
                  <input
                    id="cfg-uv4"
                    className="text-input mono"
                    placeholder={daemonStatus?.environment.keil.uv4_path ?? "自动探测"}
                    value={cfg.uv4_path ?? ""}
                    onChange={(e) => patchCfg({ uv4_path: e.target.value || null })}
                  />
                  {isDesktop() && (
                    <button
                      type="button"
                      className="btn xs"
                      onClick={() => void pickAndApply("uv4")}
                    >
                      选择
                    </button>
                  )}
                </div>
              </div>

              <div className="field">
                <label htmlFor="cfg-fw">独立固件 (.hex / .axf / .elf / .bin)</label>
                <div className="input-row">
                  <input
                    id="cfg-fw"
                    className="text-input mono"
                    placeholder="未选择独立固件时使用工程输出"
                    value={cfg.custom_firmware_path ?? ""}
                    onChange={(e) => patchCfg({ custom_firmware_path: e.target.value || null })}
                  />
                  {isDesktop() && (
                    <button
                      type="button"
                      className="btn xs"
                      onClick={() => void pickAndApply("firmware")}
                    >
                      选择
                    </button>
                  )}
                </div>
              </div>

              {cfg.custom_firmware_path && cfg.project_path && toolchainOverride !== "custom" && (
                <div className="hint-line warn">
                  「烧录并运行」会使用上面的独立固件，而不是工程输出；清空后恢复使用工程输出。
                </div>
              )}

              <div className="field">
                <label htmlFor="cfg-svd">CMSIS-SVD 描述文件</label>
                <div className="input-row">
                  <input
                    id="cfg-svd"
                    className="text-input mono"
                    placeholder="留空则按芯片型号自动查找"
                    value={cfg.svd_path ?? ""}
                    onChange={(e) => patchCfg({ svd_path: e.target.value || null })}
                  />
                  {isDesktop() && (
                    <button
                      type="button"
                      className="btn xs"
                      onClick={() => void pickAndApply("svd")}
                    >
                      选择
                    </button>
                  )}
                </div>
              </div>
            </section>

            {!isEspIdf && (
            <section className="drawer-card">
              <div className="card-head">
                <span className="card-title">烧录读保护 (STM32 / GD32)</span>
                <button type="button" className="btn xs" onClick={() => void handleSaveConfig()}>
                  保存
                </button>
              </div>
              {daemonStatus?.protection_unsupported && (
                <div className="hint-line warn">{daemonStatus.protection_unsupported}</div>
              )}
              <label className="input-row" htmlFor="cfg-auto-unlock">
                <input
                  id="cfg-auto-unlock"
                  type="checkbox"
                  checked={Boolean(cfg.auto_unlock_protection)}
                  disabled={Boolean(daemonStatus?.protection_unsupported) && !cfg.auto_unlock_protection}
                  onChange={(e) => patchCfg({ auto_unlock_protection: e.target.checked })}
                />
                <span>烧录前自动解除读保护</span>
              </label>
              <div className="hint-line">
                仅在芯片已加读保护时执行，会<b>擦除整片 Flash</b>（含保存的参数和校准数据）。关闭时遇到受保护的芯片会报错停止。
              </div>
              <label className="input-row" htmlFor="cfg-auto-lock">
                <input
                  id="cfg-auto-lock"
                  type="checkbox"
                  checked={Boolean(cfg.auto_lock_protection)}
                  disabled={Boolean(daemonStatus?.protection_unsupported) && !cfg.auto_lock_protection}
                  onChange={(e) => patchCfg({ auto_lock_protection: e.target.checked })}
                />
                <span>烧录后自动加读保护 (RDP Level 1)</span>
              </label>
              <div className="hint-line">
                用于出厂烧录：校验通过后加锁并断开调试器，目标需重新上电才能运行，之后 RTT 与在线调试不可用。日常调试请关闭。
              </div>
              <div className="hint-line">
                支持 STM32 F0/F1/F2/F3/F4/F7、G0/G4、C0、L0/L1/L4/L5、U0/U3/U5、H7、WL，以及 GD32
                F10x/F1x0/F20x/F30x/F3x0/F403/F4xx、E10x/E23x/E50x、C10x、L233；不会写入不可逆的 Level 2。
              </div>
              <div className="hint-line">GD32 芯片请选择 GD32 型号，用 STM32 型号代替可能会被拒绝。
              </div>
            </section>
            )}

            <section className="drawer-card">
              <div className="card-head">
                <span className="card-title">目标保护与录制</span>
                <button type="button" className="btn xs" onClick={() => void handleSaveConfig()}>
                  保存
                </button>
              </div>
              <label className="input-row" htmlFor="cfg-no-halt">
                <input
                  id="cfg-no-halt"
                  type="checkbox"
                  checked={Boolean(cfg.no_auto_halt)}
                  onChange={(e) => patchCfg({ no_auto_halt: e.target.checked })}
                />
                <span>实时目标保护（不自动暂停 CPU）</span>
              </label>
              <div className="hint-line">
                电机、电源类设备建议开启：断言超时和快照不再自动暂停 CPU，仍可手动执行 Fault 诊断。
              </div>
              <div className="field">
                <label htmlFor="cfg-banner">启动横幅正则</label>
                <input
                  id="cfg-banner"
                  className="text-input mono"
                  placeholder="留空使用内置规则（Booting / reset reason…）"
                  value={cfg.boot_banner_regex ?? ""}
                  onChange={(e) => patchCfg({ boot_banner_regex: e.target.value || null })}
                />
                <div className="hint-line">固件启动时必定打印的一行，用于识别设备自行重启。</div>
              </div>
              <div className="field">
                <label htmlFor="cfg-rec-max">录制目录上限 (MB)</label>
                <input
                  id="cfg-rec-max"
                  className="text-input mono"
                  type="number"
                  min={0}
                  value={cfg.recordings_max_mb ?? 0}
                  onChange={(e) =>
                    patchCfg({ recordings_max_mb: Math.max(0, Math.floor(Number(e.target.value) || 0)) })
                  }
                />
                <div className="hint-line">0 表示不自动删除；超过上限时删除最旧的录制文件。</div>
              </div>
              <div className="field">
                <label htmlFor="cfg-power-cmd">外部电源脚本</label>
                <input
                  id="cfg-power-cmd"
                  className="text-input mono"
                  placeholder="例如: python power.py {action}"
                  value={cfg.power_cycle_cmd ?? ""}
                  onChange={(e) => patchCfg({ power_cycle_cmd: e.target.value || null })}
                />
                <div className="hint-line">{"{action} 会替换为 on / off / cycle；填写后替代 J-Link 5V 供电。"}</div>
              </div>
            </section>

            <section className="drawer-card">
              <div className="card-head">
                <span className="card-title">AI MCP 一键接入</span>
                <CopyButton
                  label="复制 MCP 配置"
                  ariaLabel="复制 ProbeDock MCP 服务器 JSON 配置"
                  getText={() => mcpJsonSnippet}
                />
              </div>
              <pre className="code-snippet">{mcpJsonSnippet}</pre>
              {daemonStatus?.session.file && (
                <div className="hint-line mono">录制：{daemonStatus.session.file}</div>
              )}
            </section>

            <UpdateCard update={update} disabled={Boolean(busy)} />
          </div>
          </aside>
        )}

        {/* Zone 3: Center Adaptive Multi-Stream Terminal */}
        <main className="terminal-stage" inert={leftOpen || rightOpen}>
          <div className="terminal-toolbar" role="toolbar" aria-label="日志视图与过滤工具栏">
            <div className="toolbar-row">
              <div className="tablist" role="tablist" aria-label="日志视图模式">
                {(
                  [
                    ["split", "分屏"],
                    ["unified", "融合"],
                    ["rtt", "RTT"],
                    ["uart", "UART"],
                  ] as const
                ).map(([k, label]) => (
                  <button
                    key={k}
                    type="button"
                    role="tab"
                    aria-selected={viewMode === k}
                    onClick={() => setViewMode(k)}
                  >
                    {label}
                  </button>
                ))}
              </div>

              <div className="search-cluster" role="group" aria-label="过滤排除与查找">
                <div className="filter-box">
                  <label htmlFor="log-filter-in" className="sr-only">
                    过滤包含关键字或正则
                  </label>
                  <input
                    id="log-filter-in"
                    placeholder="过滤 (包含…)"
                    value={query}
                    onChange={(e) => setQuery(e.target.value)}
                  />
                </div>

                <div className="filter-box exclude">
                  <label htmlFor="log-exclude-in" className="sr-only">
                    排除关键字或正则
                  </label>
                  <input
                    id="log-exclude-in"
                    placeholder="排除 (!)"
                    value={exclude}
                    onChange={(e) => setExclude(e.target.value)}
                  />
                </div>

                <button
                  type="button"
                  className={`btn xs ${useRegex ? "active" : ""}`}
                  aria-pressed={useRegex}
                  title="为过滤、排除与查找切换正则表达式模式"
                  onClick={() => setUseRegex((v) => !v)}
                >
                  .*
                </button>

                <div className="filter-box find">
                  <label htmlFor="log-find-in" className="sr-only">
                    上下文定位查找 (Ctrl+F)
                  </label>
                  <input
                    ref={findInputRef}
                    id="log-find-in"
                    placeholder="查找 (Ctrl+F)"
                    value={findText}
                    onChange={(e) => {
                      setFindText(e.target.value);
                      setFindCursor(0);
                    }}
                    onKeyDown={(e) => {
                      if (e.key === "Enter") {
                        e.preventDefault();
                        if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                        stepFind(e.shiftKey ? -1 : 1);
                      }
                    }}
                  />
                  {findText.trim() && (
                    <span className="find-count mono">
                      {findResult.error
                        ? "正则错"
                        : findResult.indices.length > 0
                          ? `${
                              (((findCursor % findResult.indices.length) +
                                findResult.indices.length) %
                                findResult.indices.length) +
                              1
                            }/${findResult.indices.length}`
                          : "0"}
                    </span>
                  )}
                  <button
                    type="button"
                    className="btn xs"
                    disabled={findResult.indices.length === 0}
                    onClick={() => stepFind(-1)}
                    title="上一处匹配"
                  >
                    ↑
                  </button>
                  <button
                    type="button"
                    className="btn xs"
                    disabled={findResult.indices.length === 0}
                    onClick={() => stepFind(1)}
                    title="下一处匹配"
                  >
                    ↓
                  </button>
                  {findText && (
                    <button
                      type="button"
                      className="macro-del"
                      aria-label="清空查找"
                      onClick={() => {
                        setFindText("");
                        setFindCursor(0);
                      }}
                    >
                      ×
                    </button>
                  )}
                </div>
              </div>
            </div>

            <div className="toolbar-row">
              <button
                type="button"
                className={`btn xs ${plotOpen ? "active" : ""}`}
                aria-pressed={plotOpen}
                onClick={() => setPlotOpen((v) => !v)}
              >
                📈 波形{telemetrySamples.length > 0 ? ` (${telemetrySamples.length})` : ""}
              </button>

              <button
                type="button"
                className={`btn xs ${displayCustomCount > 0 ? "active" : ""}`}
                popoverTarget="log-display-popover"
                title="Epoch / 通道 / 级别 / 换行 / 编码帧格式"
              >
                ⚙ 显示
                {displayCustomCount > 0 && <span className="popover-badge" aria-hidden="true" />}
              </button>

              <div id="log-display-popover" popover="auto" className="display-popover">
                <div className="display-popover-grid">
                  <div className="field">
                    <label htmlFor="pop-epoch">Epoch 阶段</label>
                    <select
                      id="pop-epoch"
                      className="compact-select xs"
                      value={epochFilter}
                      onChange={(e) => setEpochFilter(e.target.value)}
                    >
                      <option value="ALL">全部 Epoch</option>
                      {epochs.map((ep) => (
                        <option key={ep} value={String(ep)}>
                          Epoch #{ep}
                        </option>
                      ))}
                    </select>
                  </div>

                  {logDevices.length > 1 && (
                    <div className="field">
                      <label htmlFor="pop-device">设备</label>
                      <select
                        id="pop-device"
                        className="compact-select xs"
                        value={deviceFilter}
                        onChange={(e) => setDeviceFilter(e.target.value)}
                      >
                        <option value="ALL">全部设备</option>
                        {logDevices.map((d) => (
                          <option key={d} value={d}>{d}</option>
                        ))}
                      </select>
                    </div>
                  )}

                  <div className="grid-2">
                    <div className="field">
                      <label htmlFor="pop-channel">RTT 通道</label>
                      <select
                        id="pop-channel"
                        className="compact-select xs"
                        value={channelFilter}
                        onChange={(e) => setChannelFilter(e.target.value)}
                      >
                        <option value="ALL">全部通道</option>
                        {channels.map(([ch, name]) => (
                          <option key={ch} value={String(ch)}>
                            RTT#{ch} {name}
                          </option>
                        ))}
                      </select>
                    </div>
                    <div className="field">
                      <label htmlFor="pop-severity">日志级别</label>
                      <select
                        id="pop-severity"
                        className="compact-select xs"
                        value={severity}
                        onChange={(e) => setSeverity(e.target.value as "ALL" | "WARN+" | "ERROR")}
                      >
                        <option value="ALL">全部级别</option>
                        <option value="WARN+">WARN + ERROR</option>
                        <option value="ERROR">仅 ERROR</option>
                      </select>
                    </div>
                  </div>

                  <div className="field">
                    <label htmlFor="pop-time">时间戳格式</label>
                    <select
                      id="pop-time"
                      className="compact-select xs"
                      value={timeMode}
                      onChange={(e) => setTimeMode(e.target.value as TimeMode)}
                    >
                      <option value="abs">绝对时间</option>
                      <option value="delta">Δt 间隔</option>
                      <option value="both">绝对 + Δt</option>
                    </select>
                  </div>

                  <div className="popover-toggles">
                    <button
                      type="button"
                      className={`btn xs ${ansiEnabled ? "active" : ""}`}
                      aria-pressed={ansiEnabled}
                      onClick={() => setAnsiEnabled((v) => !v)}
                    >
                      ANSI 色彩
                    </button>
                    <button
                      type="button"
                      className={`btn xs ${lineWrap ? "active" : ""}`}
                      aria-pressed={lineWrap}
                      onClick={() => setLineWrap((v) => !v)}
                    >
                      自动换行
                    </button>
                    <button
                      type="button"
                      className={`btn xs ${hideEmpty ? "active" : ""}`}
                      aria-pressed={hideEmpty}
                      onClick={() => setHideEmpty((v) => !v)}
                    >
                      隐藏空行
                    </button>
                    <button
                      type="button"
                      className={`btn xs ${newestFirst ? "active" : ""}`}
                      aria-pressed={newestFirst}
                      onClick={() => setNewestFirst((v) => !v)}
                    >
                      {newestFirst ? "新→旧" : "旧→新"}
                    </button>
                    <button
                      type="button"
                      className={`btn xs ${cfg.rtt_framing === "raw" ? "active" : ""}`}
                      aria-pressed={cfg.rtt_framing === "raw"}
                      title="切换 RTT 通道文本行 / Raw HEX 十六进制帧采集"
                      onClick={() => void handleToggleFraming("rtt")}
                    >
                      RTT:{cfg.rtt_framing === "raw" ? "HEX" : "行"}
                    </button>
                    <button
                      type="button"
                      className={`btn xs ${cfg.uart_framing === "raw" ? "active" : ""}`}
                      aria-pressed={cfg.uart_framing === "raw"}
                      title="切换 UART 串口文本行 / Raw HEX 十六进制帧采集"
                      onClick={() => void handleToggleFraming("uart")}
                    >
                      UART:{cfg.uart_framing === "raw" ? "HEX" : "行"}
                    </button>
                  </div>
                </div>
              </div>

              <button
                type="button"
                className={`btn xs ${autoScroll ? "active" : ""}`}
                aria-pressed={autoScroll}
                onClick={() => {
                  if (autoScroll) {
                    setAutoScroll(false);
                  } else {
                    resumeAutoScroll();
                  }
                }}
              >
                {historyRows ? "返回实时" : autoScroll ? "自动滚屏" : "锁定屏幕"}
              </button>

              {mode === "live" && (rows[0]?.id ?? 1) > 1 && (
                <button
                  type="button"
                  className="btn xs"
                  disabled={Boolean(busy)}
                  onClick={() => void handleLoadEarlierDisk()}
                  title="加载更早磁盘日志"
                >
                  ↑ 更早
                </button>
              )}

              <button
                type="button"
                className="btn xs"
                disabled={busy === "replayOpen"}
                title="历史录制回放"
                onClick={() => void openReplayModal()}
              >
                回放
              </button>

              <button
                type="button"
                className="btn xs"
                onClick={() => {
                  logViewRevision.current += 1;
                  setLiveRows([]);
                  setHistoryRows(null);
                  clearTelemetry();
                  if (daemonStatus?.session.session === sessionRef.current) {
                    afterRef.current = Math.max(afterRef.current, daemonStatus.session.last);
                  }
                }}
              >
                清屏
              </button>
            </div>
          </div>

          {plotOpen && (
            <WaveformDock
              samples={telemetrySamples}
              totalCount={telemetryTotalCount}
              onClear={clearTelemetry}
              onClose={() => setPlotOpen(false)}
            />
          )}

          {(filterError || findResult.error) && (
            <div className="inline-err-bar">
              {filterError || `查找正则无效：${findResult.error}`}
            </div>
          )}

          {viewMode === "split" ? (
            <div className="stream-grid split">
              <LogStreamPane
                title={daemonStatus?.probe_device ? `RTT · ${daemonStatus.probe_device}` : "J-Link RTT"}
                badgeClass="rtt"
                rows={rttSplit.rows}
                timeMode={timeMode}
                ansiEnabled={ansiEnabled}
                newestFirst={newestFirst}
                autoScroll={autoScroll}
                autoScrollPulse={autoScrollPulse}
                onResumeAutoScroll={resumeAutoScroll}
                wrapLines={lineWrap}
                activeFindRowId={activeFindRowId}
                findMatchSet={findMatchSet}
                emptyHint="等待 J-Link RTT 输出（点顶部「连接 J-Link」或切换 Demo）…"
                headerExtra={
                  daemonStatus?.jlink.up_channels.some((c) => c.mode === "BLOCK_IF_FIFO_FULL") ? (
                    <span className="hint-line warn">含阻塞通道</span>
                  ) : null
                }
              />
              <LogStreamPane
                title={daemonStatus?.uart_device ? `串口 · ${daemonStatus.uart_device}` : "串口 UART"}
                badgeClass="uart"
                rows={uartSplit.rows}
                timeMode={timeMode}
                ansiEnabled={ansiEnabled}
                newestFirst={newestFirst}
                autoScroll={autoScroll}
                autoScrollPulse={autoScrollPulse}
                onResumeAutoScroll={resumeAutoScroll}
                wrapLines={lineWrap}
                activeFindRowId={activeFindRowId}
                findMatchSet={findMatchSet}
                emptyHint="等待串口 UART 输出（在顶部选择 COM 口并点击「打开串口」）…"
              />
            </div>
          ) : (
            <div className="stream-grid">
              <LogStreamPane
                title={
                  viewMode === "rtt"
                    ? "J-Link RTT"
                    : viewMode === "uart"
                      ? "串口 UART"
                      : "全通道融合时间线"
                }
                badgeClass={viewMode === "uart" ? "uart" : "rtt"}
                rows={unifiedFiltered.rows}
                timeMode={timeMode}
                ansiEnabled={ansiEnabled}
                newestFirst={newestFirst}
                autoScroll={autoScroll}
                autoScrollPulse={autoScrollPulse}
                onResumeAutoScroll={resumeAutoScroll}
                wrapLines={lineWrap}
                activeFindRowId={activeFindRowId}
                findMatchSet={findMatchSet}
                emptyHint="暂无匹配日志…"
              />
            </div>
          )}

          {/* Command TX Console + Quick Macros */}
          <div className="tx-dock">
            <div className="macro-strip" aria-label="快捷交互指令">
              {macros.map((m) => (
                <span key={m.id} className="macro-chip">
                  <button
                    type="button"
                    style={{ border: 0, background: "transparent", padding: 0 }}
                    title={`${m.target.toUpperCase()} (${m.mode}): ${m.payload} — 单击直接发送，Shift+单击填入输入框`}
                    onClick={(e) => {
                      if (e.shiftKey) {
                        setTxTarget(m.target);
                        setTxMode(m.mode);
                        setTxEnding(m.ending);
                        setTxText(m.payload);
                      } else {
                        void handleSendPayload(m.target, m.mode, m.ending, m.payload, false);
                      }
                    }}
                  >
                    <span className="macro-tag">{m.target}</span> {m.label}
                  </button>
                  {!m.builtin && (
                    <button
                      type="button"
                      className="macro-del"
                      aria-label={`删除快捷指令 ${m.label}`}
                      onClick={() => deleteMacro(m.id)}
                    >
                      ×
                    </button>
                  )}
                </span>
              ))}
              <button
                type="button"
                className="btn xs"
                onClick={() => {
                  setMacroLabel("");
                  setMacroOpen(true);
                }}
              >
                + 存为快捷指令
              </button>
            </div>

            <form className="tx-form" onSubmit={handleTxSubmit}>
              <label htmlFor="tx-target" className="sr-only">
                发送通道
              </label>
              <select
                id="tx-target"
                className="compact-select xs"
                value={txTarget}
                onChange={(e) => setTxTarget(e.target.value as "rtt" | "uart")}
              >
                <option value="rtt">RTT Down</option>
                <option value="uart">UART TX</option>
              </select>

              {txTarget === "rtt" && (
                <select
                  className="compact-select xs"
                  aria-label="RTT Down 通道号"
                  value={txChannel}
                  onChange={(e) => setTxChannel(Number(e.target.value))}
                >
                  {(daemonStatus?.jlink.down_channels.length
                    ? daemonStatus.jlink.down_channels
                    : [{ index: 0, name: "Terminal" }]
                  ).map((c) => (
                    <option key={c.index} value={c.index}>
                      #{c.index} {c.name}
                    </option>
                  ))}
                </select>
              )}

              <select
                className="compact-select xs"
                aria-label="编码格式"
                value={txMode}
                onChange={(e) => setTxMode(e.target.value as "utf8" | "hex")}
              >
                <option value="utf8">UTF-8</option>
                <option value="hex">HEX</option>
              </select>

              {txMode === "utf8" && (
                <select
                  className="compact-select xs"
                  aria-label="换行符"
                  value={txEnding}
                  onChange={(e) =>
                    setTxEnding(e.target.value as "lf" | "crlf" | "cr" | "none")
                  }
                >
                  <option value="crlf">\r\n</option>
                  <option value="lf">\n</option>
                  <option value="cr">\r</option>
                  <option value="none">无换行</option>
                </select>
              )}

              <label htmlFor="tx-command-input" className="sr-only">
                输入下发给设备的指令
              </label>
              <input
                id="tx-command-input"
                className="tx-input"
                placeholder={
                  txMode === "hex"
                    ? "输入十六进制字节，例如 AA 55 01 0D 0A"
                    : "向设备发送文本指令 (Enter 发送 · ↑/↓ 历史记录)…"
                }
                value={txText}
                onChange={(e) => setTxText(e.target.value)}
                onKeyDown={handleTxKeyDown}
              />

              <button type="submit" className="btn xs primary">
                发送
              </button>
            </form>
          </div>
        </main>

        {/* Zone 4: Slide-Over Right AI-Loop & Fault Inspector Drawer */}
        {rightOpen && (
          <aside
            id="right-inspector-drawer"
            ref={rightDrawerRef}
            className="right-drawer"
            role="dialog"
            aria-label="Fault 与闭环检查器"
          >
            <div className="inspector-head">
              <div className="tablist" role="tablist" aria-label="检查器面板">
                {(
                  [
                    ["diagnose", "Fault 现场"],
                    ["build", "编译与烧录"],
                    ["svd", "外设 SVD"],
                    ["bench", "通道与控制"],
                  ] as const
                ).map(([k, label]) => (
                  <button
                    key={k}
                    type="button"
                    role="tab"
                    aria-selected={inspectorTab === k}
                    onClick={() => setInspectorTab(k)}
                  >
                    {label}
                  </button>
                ))}
              </div>
              <button
                type="button"
                className="btn xs"
                style={{ marginBottom: 4 }}
                onClick={() => closeRight(true)}
                aria-label="收起检查器"
                title="点击外部窗口或按 Esc 自动收起"
              >
                ✕
              </button>
            </div>

          {inspectorTab === "diagnose" && (
            <div
              role="tabpanel"
              aria-label="Fault 现场"
              className="drawer-scroll"
            >
            <div className="card-head">
              <span className="card-title">Cortex-M 内核诊断</span>
              <div className="toolbar-row">
                <button
                  type="button"
                  className="btn xs primary"
                  disabled={Boolean(busy)}
                  onClick={() => void handleDiagnose()}
                >
                  采样现场
                </button>
                {diagnosis && (
                  <CopyButton
                    label="复制 AI 上下文"
                    ariaLabel="复制故障诊断 Markdown 上下文"
                    getText={() => buildAiCrashMarkdown(diagnosis, daemonStatus)}
                  />
                )}
              </div>
            </div>

            {!diagnosis ? (
              <div className="drawer-card">
                <div className="hint-line">
                  点击上方 <b>Fault 诊断</b> 或工具栏采样：自动读取寄存器、CFSR/HFSR/BFAR/MMFAR、异常栈帧 (MSP/PSP) 并结合 ELF/AXF 符号解析源文件行号。
                </div>
              </div>
            ) : (
              <>
                <div className="drawer-card">
                  <div className="card-head">
                    <b>{diagnosis.arch_family}</b>
                    <span
                      className={`src-badge ${diagnosis.active_exception ? "uart" : "rtt"}`}
                    >
                      {diagnosis.active_exception ?? "Thread Mode"}
                    </span>
                  </div>
                  <div className="hint-line">
                    状态: {diagnosis.halted ? "Halted" : "Running"}
                    {diagnosis.kept_halted_on_fault ? " · 处于异常中断已保持暂停" : ""}
                  </div>
                  {diagnosis.reset_reason && (
                    <div className="hint-line warn">最近复位原因: {diagnosis.reset_reason}</div>
                  )}
                  <div className="loc-card mono">
                    <span className="hint-line">PC: {formatLoc(diagnosis.pc_location)}</span>
                    <span className="hint-line">LR: {formatLoc(diagnosis.lr_location)}</span>
                  </div>
                </div>

                {diagnosis.fault_hints.length > 0 && (
                  <div className="drawer-card">
                    <span className="card-title">故障原因解码</span>
                    {diagnosis.fault_hints.map((h, i) => (
                      <div key={i} className="diag-item warning">
                        {h}
                      </div>
                    ))}
                  </div>
                )}

                {diagnosis.exception_frame && (
                  <div className="drawer-card">
                    <span className="card-title">
                      异常栈帧 ({diagnosis.exception_frame.SP_SOURCE} @{" "}
                      {diagnosis.exception_frame.FRAME_ADDR})
                    </span>
                    {diagnosis.exception_pc_location && (
                      <div className="loc-card mono">
                        <span className="hint-line ok">
                          触发 PC: {formatLoc(diagnosis.exception_pc_location)}
                        </span>
                        <span className="hint-line">
                          触发 LR: {formatLoc(diagnosis.exception_lr_location)}
                        </span>
                      </div>
                    )}
                    <div className="kv-grid">
                      {Object.entries(diagnosis.exception_frame).map(([k, v]) => (
                        <div key={k} className="kv-item">
                          <span>{k}</span>
                          <span>{v}</span>
                        </div>
                      ))}
                    </div>
                  </div>
                )}

                {diagnosis.stack_backtrace.length > 0 && (
                  <div className="drawer-card">
                    <span className="card-title">栈回溯线索</span>
                    {diagnosis.stack_backtrace.map((f) => (
                      <div key={f.slot} className="loc-card mono">
                        <span className="hint-line">{f.slot}</span>
                        <span>{formatLoc(f.location)}</span>
                      </div>
                    ))}
                  </div>
                )}

                {Object.keys(diagnosis.fault_registers).length > 0 && (
                  <div className="drawer-card">
                    <span className="card-title">Fault Registers</span>
                    <div className="kv-grid">
                      {Object.entries(diagnosis.fault_registers).map(([k, v]) => (
                        <div key={k} className="kv-item">
                          <span>{k}</span>
                          <span>{v}</span>
                        </div>
                      ))}
                    </div>
                  </div>
                )}

                <div className="drawer-card">
                  <span className="card-title">核心寄存器</span>
                  <div className="kv-grid">
                    {Object.entries(diagnosis.registers).map(([k, v]) => (
                      <div key={k} className="kv-item">
                        <span>{k}</span>
                        <span>{v}</span>
                      </div>
                    ))}
                  </div>
                </div>
              </>
            )}
            </div>
          )}

          {inspectorTab === "build" && (
            <div
              role="tabpanel"
              aria-label="编译与烧录"
              className="drawer-scroll"
            >
            {buildResult ? (
              <div className="drawer-card">
                <div className="card-head">
                  <b>
                    {buildResult.success ? "编译成功" : "编译失败"} · {buildResult.target_name}
                  </b>
                  <span className="hint-line mono">{buildResult.duration_ms}ms</span>
                </div>
                <div className="hint-line">
                  {buildResult.errors} 错误 · {buildResult.warnings} 警告 · {buildResult.device}
                </div>
                {buildResult.artifact_note && (
                  <div className="hint-line warn">{buildResult.artifact_note}</div>
                )}
                {buildResult.rtt_address && (
                  <div className="hint-line ok mono">
                    _SEGGER_RTT = {buildResult.rtt_address}
                  </div>
                )}
                {buildResult.footprint && (
                  <div className="loc-card" style={{ gap: 6 }}>
                    <div className="card-head mono" style={{ fontSize: 11 }}>
                      <span>
                        Flash: {(buildResult.footprint.flash_used_bytes / 1024).toFixed(1)} KB
                        {buildResult.footprint.flash_limit_bytes
                          ? ` / ${(buildResult.footprint.flash_limit_bytes / 1024).toFixed(0)} KB`
                          : ""}
                      </span>
                      {typeof buildResult.footprint.flash_delta_bytes === "number" && (
                        <span className="hint-line">
                          {buildResult.footprint.flash_delta_bytes >= 0 ? "+" : ""}
                          {buildResult.footprint.flash_delta_bytes} B
                        </span>
                      )}
                    </div>
                    {buildResult.footprint.flash_limit_bytes && (
                      <div className="budget-track">
                        <div
                          className="budget-fill"
                          style={{
                            width: `${Math.min(
                              100,
                              (buildResult.footprint.flash_used_bytes * 100) /
                                buildResult.footprint.flash_limit_bytes
                            ).toFixed(1)}%`,
                          }}
                        />
                      </div>
                    )}
                    <div className="card-head mono" style={{ fontSize: 11 }}>
                      <span>
                        RAM: {(buildResult.footprint.ram_used_bytes / 1024).toFixed(1)} KB
                        {buildResult.footprint.ram_limit_bytes
                          ? ` / ${(buildResult.footprint.ram_limit_bytes / 1024).toFixed(0)} KB`
                          : ""}
                      </span>
                      {typeof buildResult.footprint.ram_delta_bytes === "number" && (
                        <span className="hint-line">
                          {buildResult.footprint.ram_delta_bytes >= 0 ? "+" : ""}
                          {buildResult.footprint.ram_delta_bytes} B
                        </span>
                      )}
                    </div>
                    {buildResult.footprint.ram_limit_bytes && (
                      <div className="budget-track">
                        <div
                          className="budget-fill"
                          style={{
                            width: `${Math.min(
                              100,
                              (buildResult.footprint.ram_used_bytes * 100) /
                                buildResult.footprint.ram_limit_bytes
                            ).toFixed(1)}%`,
                          }}
                        />
                      </div>
                    )}
                  </div>
                )}
                {buildResult.diagnostics.slice(0, 30).map((d, idx) => (
                  <div
                    key={idx}
                    className={`diag-item ${d.severity === "error" ? "error" : "warning"}`}
                  >
                    <div className="mono hint-line">
                      {d.file ?? "build"}:{d.line ?? "-"} {d.code ? `[${d.code}]` : ""}
                    </div>
                    <div>{d.message}</div>
                  </div>
                ))}
                {buildResult.raw_log_tail && (
                  <pre className="code-snippet">{buildResult.raw_log_tail}</pre>
                )}
              </div>
            ) : (
              <div className="drawer-card">
                <div className="hint-line">尚未执行编译，点击顶部“编译 Build”或“编译+烧录”开始。</div>
              </div>
            )}

            {flashResult && (
              <div className="drawer-card">
                <div className="card-head">
                  <b>最近烧录结果</b>
                  <span className="hint-line mono">{flashResult.duration_ms}ms</span>
                </div>
                <div className="hint-line mono">
                  写入：{flashResult.skipped_identical ? "0 B (回读校验一致，已跳过擦写)" : `${flashResult.bytes_written} Bytes`}
                </div>
                <div className="hint-line mono">固件：{flashResult.firmware_path}</div>
                {flashResult.protection && (
                  <div className="hint-line">
                    读保护：
                    {[
                      flashResult.protection.unlocked && "烧录前已解除（全片擦除）",
                      flashResult.protection.locked && "烧录后已加锁 (Level 1)",
                    ]
                      .filter(Boolean)
                      .join("，")}
                    {flashResult.protection.note ? `。${flashResult.protection.note}` : ""}
                  </div>
                )}
                <div className="hint-line mono">
                  RTT：{flashResult.rtt_attached ? "已挂载" : "未发现"}
                  {flashResult.rtt_address ? ` @ ${flashResult.rtt_address}` : ""}
                </div>
              </div>
            )}
            </div>
          )}

          {inspectorTab === "svd" && (
            <div
              role="tabpanel"
              aria-label="外设 SVD"
              className="drawer-scroll"
            >
            <div className="drawer-card">
              <div className="card-head">
                <span className="card-title">CMSIS-SVD 外设寄存器</span>
                <button
                  type="button"
                  className="btn xs primary"
                  disabled={Boolean(busy)}
                  onClick={() =>
                    void runAction("svdList", async () => {
                      const res = await api.listPeripherals(cfg.svd_path ?? undefined, svdFilter);
                      setSvdPeriphs(res.peripherals);
                      setSvdLoadedFrom(`${res.device} · ${res.svd_path}`);
                    })
                  }
                >
                  加载外设
                </button>
              </div>
              <input
                className="text-input mono"
                placeholder="筛选外设名，如 RCC / USART1 / GPIOA"
                value={svdFilter}
                onChange={(e) => setSvdFilter(e.target.value)}
              />
              {svdLoadedFrom && <div className="hint-line mono">{svdLoadedFrom}</div>}
              {svdPeriphs.length > 0 && (
                <div className="input-row">
                  <select
                    className="select-input mono"
                    aria-label="选择 SVD 外设"
                    value={selectedPeriph || svdPeriphs[0]?.name || ""}
                    onChange={(e) => setSelectedPeriph(e.target.value)}
                  >
                    {svdPeriphs
                      .filter(
                        (p) =>
                          !svdFilter.trim() ||
                          p.name.toLowerCase().includes(svdFilter.trim().toLowerCase())
                      )
                      .map((p) => (
                        <option key={p.name} value={p.name}>
                          {p.name} ({p.base_address} · {p.register_count} regs)
                        </option>
                      ))}
                  </select>
                  <button
                    type="button"
                    className="btn xs"
                    disabled={Boolean(busy)}
                    onClick={() =>
                      void runAction("svdRead", async () => {
                        const target = selectedPeriph || svdPeriphs[0]?.name;
                        if (!target) return;
                        const res = await api.readPeripheral(
                          target,
                          undefined,
                          cfg.svd_path ?? undefined
                        );
                        setSelectedPeriph(res.peripheral);
                        setSvdRegisters(res.registers);
                        setSvdSkipped(res.skipped ?? []);
                      })
                    }
                  >
                    读取
                  </button>
                </div>
              )}
            </div>

            {svdSkipped.length > 0 && (
              <div className="drawer-card">
                <span className="card-title">未读取的寄存器</span>
                {svdSkipped.map((reg) => (
                  <div key={reg.name} className="hint-line mono">
                    {reg.name} ({reg.address})：{reg.reason}
                  </div>
                ))}
              </div>
            )}

            {svdRegisters.map((reg) => (
              <div key={reg.name} className="drawer-card">
                <div className="card-head mono">
                  <b>
                    {selectedPeriph}.{reg.name} ({reg.offset})
                  </b>
                  <span style={{ color: "var(--accent)" }}>{reg.raw_value}</span>
                </div>
                {reg.fields.length > 0 && (
                  <div className="kv-grid">
                    {reg.fields.map((f) => (
                      <div key={`${reg.name}-${f.name}-${f.bits}`} className="kv-item">
                        <span>
                          {f.name}
                          {f.bits}
                        </span>
                        <span>{f.hex}</span>
                      </div>
                    ))}
                  </div>
                )}
              </div>
            ))}
            </div>
          )}

          {inspectorTab === "bench" && (
            <div
              role="tabpanel"
              aria-label="通道与控制"
              className="drawer-scroll"
            >
            <div className="drawer-card">
              <div className="card-head">
                <span className="card-title">SWO/ITM 与探针供电</span>
              </div>
              <div className="toolbar-row">
                <button
                  type="button"
                  className={`btn xs ${daemonStatus?.jlink.swo_active ? "active" : ""}`}
                  onClick={() =>
                    void runAction("swo", async () => {
                      await api.swoControl(daemonStatus?.jlink.swo_active ? "stop" : "start");
                      await refreshStatus(false, false);
                    })
                  }
                >
                  {daemonStatus?.jlink.swo_active ? "停止 SWO" : "开启 SWO (Port 0)"}
                </button>
                <button
                  type="button"
                  className="btn xs"
                  onClick={() =>
                    void runAction("pwrCycle", async () => {
                      await api.targetPower("cycle");
                    })
                  }
                >
                  5V 断电重启
                </button>
                <button
                  type="button"
                  className="btn xs"
                  onClick={() =>
                    void runAction("pwrOn", async () => {
                      await api.targetPower("on");
                    })
                  }
                >
                  5V 开
                </button>
                <button
                  type="button"
                  className="btn xs"
                  onClick={() =>
                    void runAction("pwrOff", async () => {
                      await api.targetPower("off");
                    })
                  }
                >
                  5V 关
                </button>
              </div>
            </div>
            <div className="drawer-card">
              <span className="card-title">RTT 通道描述符</span>
              {(daemonStatus?.jlink.up_channels ?? []).length === 0 &&
              (daemonStatus?.jlink.down_channels ?? []).length === 0 ? (
                <div className="hint-line">连接直连 J-Link 并挂载 RTT 后在此显示所有 Up/Down 环形缓冲。</div>
              ) : (
                <>
                  {[
                    ...(daemonStatus?.jlink.up_channels ?? []),
                    ...(daemonStatus?.jlink.down_channels ?? []),
                  ].map((c) => (
                    <div key={`${c.direction}-${c.index}`} className="loc-card mono">
                      <div className="card-head">
                        <span>
                          {c.direction.toUpperCase()}#{c.index} {c.name}
                        </span>
                        <span>{c.buffer_size} B</span>
                      </div>
                      <span
                        className={`hint-line ${
                          c.mode === "BLOCK_IF_FIFO_FULL" ? "warn" : "ok"
                        }`}
                      >
                        模式: {c.mode ?? "NO_BLOCK_SKIP"}
                      </span>
                    </div>
                  ))}
                </>
              )}
            </div>

            <div className="drawer-card">
              <span className="card-title">工具链自动探测</span>
              <div className="hint-line">
                后端:{" "}
                <strong className="mono">{daemonStatus?.active_backend ?? "jlink_dll"}</strong>
              </div>
              <div className="hint-line">
                J-Link:{" "}
                {daemonStatus?.environment.jlink.dll_path ??
                  daemonStatus?.environment.jlink.dir ??
                  "未发现"}
              </div>
              <div className="hint-line">
                Keil UV4: {daemonStatus?.environment.keil.uv4_path ?? "未发现"}
              </div>
              {daemonStatus?.environment.tooling?.cube_clt_dir && (
                <div className="hint-line mono">
                  CubeCLT: {daemonStatus.environment.tooling.cube_clt_dir}
                </div>
              )}
              {daemonStatus?.environment.tooling?.cmake_path && (
                <div className="hint-line mono">
                  CMake: {daemonStatus.environment.tooling.cmake_path}
                </div>
              )}
              {daemonStatus?.environment.tooling?.arm_gcc_path && (
                <div className="hint-line mono">
                  ARM-GCC: {daemonStatus.environment.tooling.arm_gcc_path}
                </div>
              )}
              {daemonStatus?.environment.tooling?.cargo_path && (
                <div className="hint-line mono">
                  Cargo: {daemonStatus.environment.tooling.cargo_path}
                </div>
              )}
              <div className="hint-line mono">
                Session: {daemonStatus?.session.session ?? "-"} ({daemonStatus?.session.first ?? 1}..
                {daemonStatus?.session.last ?? 0})
              </div>
            </div>
            </div>
          )}
          </aside>
        )}
      </div>

      {/* Save Macro Modal (<dialog> per modern-web-guidance) */}
      <dialog ref={macroDialogRef} closedby="any" aria-labelledby="macro-dlg-title">
        <form className="dialog-body" onSubmit={handleSaveMacro}>
          <h1 id="macro-dlg-title">保存为快捷交互指令</h1>
          <div className="field">
            <label htmlFor="macro-name-input">按钮显示名称</label>
            <input
              id="macro-name-input"
              className="text-input"
              autoFocus
              placeholder="例如：校准零点"
              value={macroLabel}
              onChange={(e) => setMacroLabel(e.target.value)}
            />
          </div>
          <div className="hint-line mono">
            将绑定当前发送栏：[{txTarget.toUpperCase()} · {txMode} · {txEnding}]{" "}
            {txText.trim() || "(输入框当前为空)"}
          </div>
          <div className="dialog-actions">
            <button type="button" className="btn" onClick={() => setMacroOpen(false)}>
              取消
            </button>
            <button type="submit" className="btn primary" disabled={!txText.trim()}>
              保存指令
            </button>
          </div>
        </form>
      </dialog>

      {/* Session Recording Replay Modal (<dialog>) */}
      <dialog
        ref={replayDialogRef}
        className="replay-dialog"
        closedby="any"
        aria-labelledby="replay-dlg-title"
      >
        <div className="dialog-body">
          <div className="card-head">
            <h1 id="replay-dlg-title">历史录制会话离线回放</h1>
            <button type="button" className="btn xs" onClick={() => setReplayOpen(false)}>
              关闭
            </button>
          </div>

          <div className="toolbar-row">
            <select
              className="compact-select xs"
              aria-label="回放流筛选"
              value={replaySource}
              onChange={(e) => {
                const s = e.target.value;
                setReplaySource(s);
                if (replayFile) void loadReplayPage(replayFile, 0, s, replayContains);
              }}
            >
              <option value="ALL">全部来源</option>
              <option value="RTT">RTT</option>
              <option value="UART">UART</option>
              <option value="SWO">SWO</option>
              <option value="SYS">SYS</option>
            </select>
            <input
              className="text-input mono"
              style={{ maxWidth: 260 }}
              placeholder="关键字筛选回放内容…"
              value={replayContains}
              onChange={(e) => setReplayContains(e.target.value)}
            />
            <button
              type="button"
              className="btn xs"
              disabled={!replayFile}
              onClick={() => void loadReplayPage(replayFile, 0, replaySource, replayContains)}
            >
              筛选
            </button>
            <span className="hint-line mono" style={{ marginLeft: "auto" }}>
              共 {replayTotal} 条 · 当前偏移 {replayOffset}
            </span>
          </div>

          {replayError && <div role="alert" className="inline-err-bar">{replayError}</div>}
          {replayLoading && <div role="status" className="hint-line">正在读取录制…</div>}

          <div className="replay-grid">
            <div className="replay-list" role="region" aria-label="会话录制文件列表">
              {replaySessions.length === 0 ? (
                <div className="hint-line" style={{ padding: 8 }}>
                  暂无已保存的 .jsonl 录制文件
                </div>
              ) : (
                replaySessions.map((s) => (
                  <button
                    key={s.file}
                    type="button"
                    className={`replay-file-btn mono ${replayFile === s.file ? "active" : ""}`}
                    onClick={() =>
                      void loadReplayPage(s.file, 0, replaySource, replayContains)
                    }
                  >
                    <div>
                      {s.active ? "● " : ""}
                      {s.file}
                    </div>
                    <div className="hint-line">
                      {(s.size_bytes / 1024).toFixed(1)} KB ·{" "}
                      {new Date(s.modified_ms).toLocaleString()}
                    </div>
                  </button>
                ))
              )}
            </div>

            <div className="replay-rows">
              {replayRows.length === 0 ? (
                <div className="hint-line">选择左侧录制文件以查看日志记录。</div>
              ) : (
                replayRows.map((r) => {
                  const dir = rowDirection(r);
                  const sev = levelOf(r);
                  const rowCls = [
                    "log-row",
                    dir === "tx" ? "is-tx" : dir === "rx" ? "is-rx" : "",
                    sev === "ERROR" ? "is-err" : sev === "WARN" ? "is-warn" : "",
                  ]
                    .filter(Boolean)
                    .join(" ");
                  return (
                    <div key={`${r.id}-${r.ts}`} className={rowCls}>
                      <span className="ts-col">{formatClock(r.ts)}</span>
                      <RowTagBadges row={r} />
                      <span className="msg-col">{formatRowDisplayText(r)}</span>
                    </div>
                  );
                })
              )}
            </div>
          </div>

          <div className="dialog-actions">
            <button
              type="button"
              className="btn xs"
              disabled={replayLoading || !replayView?.previousOffsets.length}
              onClick={() => {
                if (!replayView?.previousOffsets.length) return;
                const { previousOffsets, source, contains } = replayView;
                void loadReplayPage(
                  replayFile,
                  previousOffsets[previousOffsets.length - 1],
                  source,
                  contains,
                  previousOffsets.slice(0, -1)
                );
              }}
            >
              ← 上一页
            </button>
            <button
              type="button"
              className="btn xs"
              disabled={replayLoading || replayNextOffset === null}
              onClick={() => {
                if (!replayView || replayNextOffset === null) return;
                const { previousOffsets, source, contains } = replayView;
                void loadReplayPage(
                  replayFile,
                  replayNextOffset,
                  source,
                  contains,
                  [...previousOffsets, replayOffset]
                );
              }}
            >
              下一页 →
            </button>
          </div>
        </div>
      </dialog>

      {/* Non-layout-shifting top-layer toast queue */}
      <div
        ref={toastPopoverRef}
        className="toast-popover"
        popover="manual"
        role="region"
        aria-label="状态通知"
      >
        <p className="sr-only" aria-live="polite">
          {toasts.length > 0 ? toasts[toasts.length - 1].text : ""}
        </p>
        {toasts.length > 0 && (
          <div
            className="toast-stack"
            onPointerEnter={() => {
              toastHoldRef.current = true;
              if (toastTimerRef.current !== null) {
                window.clearTimeout(toastTimerRef.current);
                toastTimerRef.current = null;
              }
            }}
            onPointerLeave={() => {
              toastHoldRef.current = false;
              armToastTimer();
            }}
            onFocus={() => {
              toastHoldRef.current = true;
              if (toastTimerRef.current !== null) {
                window.clearTimeout(toastTimerRef.current);
                toastTimerRef.current = null;
              }
            }}
            onBlur={(e) => {
              if (!e.currentTarget.contains(e.relatedTarget as Node | null)) {
                toastHoldRef.current = false;
                armToastTimer();
              }
            }}
          >
            <div className="toast-head">
              <span>状态通知 ({toasts.length}) · 3s 无操作或点空白自动隐藏</span>
              <button
                type="button"
                className="macro-del"
                aria-label="关闭全部通知"
                onClick={dismissToasts}
              >
                ×
              </button>
            </div>
            {toasts.map((t) => (
              <div key={t.id} className={`toast-item ${t.kind}`}>
                <span className="toast-item-text">
                  {t.text}
                  {t.count > 1 ? ` ×${t.count}` : ""}
                </span>
                {t.actionLabel && t.onAction && (
                  <button
                    type="button"
                    data-opens-right="1"
                    className="btn xs"
                    onClick={() => {
                      t.onAction?.();
                      dismissToasts();
                    }}
                  >
                    {t.actionLabel}
                  </button>
                )}
              </div>
            ))}
          </div>
        )}
      </div>
    </div>
  );
}

createRoot(document.getElementById("root")!).render(<App />);
