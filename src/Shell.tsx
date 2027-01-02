import { useEffect, useRef, type ReactNode } from "react";
import { version } from "../package.json";
import { api, isDesktop } from "./api";
import { DeviceTabs } from "./DevicePanel";
import { Icon } from "./ui";
import type { Panel, ResetMode, Workbench } from "./workbench";
import { baseName, updateLabel } from "./workbenchRules";

const NAV: { panel: Panel; label: string; title: string }[] = [
  { panel: "device", label: "设备", title: "芯片、调试器、串口" },
  { panel: "project", label: "工程", title: "工程文件、编译与烧录" },
  { panel: "debug", label: "调试", title: "死机现场、外设寄存器、通道与供电" },
];

export function NavRail({ w }: { w: Workbench }) {
  const release = w.update.info?.release;
  return (
    <nav className="rail" aria-label="主导航">
      {NAV.map((n) => {
        const on = !w.settings && w.panel === n.panel;
        return (
          <button
            key={n.panel}
            type="button"
            className="rail-item"
            aria-pressed={on}
            title={n.title}
            onClick={() => w.setPanel(on ? null : n.panel)}
          >
            <Icon name={n.panel} size={20} />
            {n.label}
          </button>
        );
      })}
      <button
        type="button"
        className="rail-item"
        title="查看以前录下的日志"
        disabled={w.busy === "replayOpen"}
        onClick={() => void w.openReplayModal()}
      >
        <Icon name="recording" size={20} />
        录制
      </button>
      <button
        type="button"
        className="rail-item rail-end"
        aria-pressed={Boolean(w.settings)}
        title={release ? `有新版本 ${release.version}` : "外观、工具路径、AI 接入、软件更新"}
        onClick={() => w.setSettings(w.settings ? null : release ? "about" : "general")}
      >
        <Icon name="settings" size={20} />
        设置
        {release && <span className="rail-badge" aria-label="有新版本" />}
      </button>
    </nav>
  );
}

export function TopBar({ w }: { w: Workbench }) {
  const { cfg, busy, working, jobText } = w;
  const lock = Boolean(cfg.auto_lock_protection) && !w.isEspIdf;
  const release = w.update.info?.release;
  const noBuild = !cfg.project_path && w.toolchainOverride !== "custom" ? "请先选择工程" : undefined;
  const noFlash = noBuild && !cfg.custom_firmware_path ? "请先选择工程或固件" : undefined;
  const label = (key: string, idle: string, run: string) => (busy === key ? (jobText ?? run) : idle);
  const linked = Boolean(w.daemonStatus?.jlink.connected || w.daemonStatus?.jlink.rtt_active || w.daemonStatus?.uart.active);
  return (
    <header className="topbar">
      <div className="row grow">
        <DeviceTabs
          devices={w.devices}
          disabled={Boolean(busy)}
          onSwitch={(name) => void w.handleDeviceAction({ action: "switch", name })}
        />
        <button
          type="button"
          className="context"
          title={cfg.project_path ?? "还没有选择工程"}
          onClick={() => w.setPanel("project")}
        >
          <strong>{cfg.device || "未设置芯片"}</strong>
          <span>{baseName(cfg.project_path) || "未选择工程"}</span>
        </button>
        {linked ? (
          <button type="button" className="btn quiet" disabled={Boolean(busy)} onClick={() => void w.handleDisconnect()}>
            全部断开
          </button>
        ) : (
          <button
            type="button"
            className="btn"
            disabled={Boolean(busy)}
            title={w.isEspChip ? "打开串口。需要断点时再单独连接调试器" : "同时连接调试器和串口"}
            onClick={() => void w.handleConnect()}
          >
            {busy === "connect" ? "连接中…" : "连接设备"}
          </button>
        )}
      </div>

      <div className="row">
        {release && (
          <button type="button" className="btn notice" onClick={() => w.setSettings("about")}>
            更新到 {release.version}
          </button>
        )}
        <div className="row" role="group" aria-label="编译与烧录">
          {w.isEspIdf && (
            <label
              className="inline-check"
              title="只更新程序，速度更快。改过分区表、引导程序，或随固件烧录的图片、字库后，请取消勾选全部烧录一次。"
            >
              <input type="checkbox" checked={w.appOnly} onChange={(e) => w.setAppOnly(e.target.checked)} />
              仅程序
            </label>
          )}
          <button type="button" className="btn" disabled={working || Boolean(noBuild)} title={noBuild} onClick={() => void w.handleBuild()}>
            {label("build", "编译", "编译中…")}
          </button>
          <button type="button" className="btn" disabled={working || Boolean(noFlash)} title={noFlash} onClick={() => void w.handleFlash()}>
            {label("flash", lock ? "烧录并加锁" : "烧录", "烧录中…")}
          </button>
          <button type="button" className="btn primary" disabled={working || Boolean(noBuild)} title={noBuild} onClick={() => void w.handleBuildAndFlash()}>
            {label("bf", lock ? "编译、烧录并加锁" : "编译并烧录", "编译中…")}
          </button>
        </div>
        <span className="divider" aria-hidden="true" />
        <div className="row" role="group" aria-label="运行控制">
          <span className="split-btn">
            <button
              type="button"
              className="btn"
              disabled={working}
              onClick={() => void w.runAction("reset", () => resetTarget(w))}
            >
              复位
            </button>
            {!w.isEspIdf && (
              <select
                aria-label="复位方式"
                title={w.isProbeRs ? "当前调试器只支持普通复位" : "复位方式"}
                value={w.effectiveResetMode}
                disabled={w.isProbeRs}
                onChange={(e) => w.setResetMode(e.target.value as ResetMode)}
              >
                <option value="normal">普通</option>
                <option value="core">仅内核</option>
                <option value="pin">NRST 引脚</option>
              </select>
            )}
          </span>
          <button
            type="button"
            className="btn"
            disabled={w.coreDebugOff}
            title={w.coreDebugHint ?? "让芯片停在当前位置"}
            onClick={() => void w.runAction("halt", () => control("halt"))}
          >
            暂停
          </button>
          <button
            type="button"
            className="btn"
            disabled={w.coreDebugOff}
            title={w.coreDebugHint ?? "从停住的位置继续运行"}
            onClick={() => void w.runAction("go", () => control("go"))}
          >
            继续
          </button>
          <button
            type="button"
            className="btn"
            disabled={Boolean(busy) || w.coreDebugOff}
            title={w.coreDebugHint ?? "读取寄存器和调用栈，定位停在哪一行"}
            onClick={() => void w.handleDiagnose()}
          >
            {busy === "diagnose" ? "读取中…" : "死机现场"}
          </button>
        </div>
      </div>
    </header>
  );
}

export function StatusBar({ w }: { w: Workbench }) {
  const st = w.daemonStatus;
  const { info, checking, checkError } = w.update;
  const release = info?.release;
  const loops = st?.session.reset_loop_detected;
  const loopDevice = st?.session.reset_loop_devices?.find(Boolean);
  const offline = w.mode === "live" && w.serviceError;
  return (
    <footer className="statusbar">
      <div className="row grow">
        {w.mode === "demo" ? (
          <span>演示数据</span>
        ) : offline ? (
          <button type="button" className="status-alert" title={w.serviceError ?? undefined} onClick={() => void w.refreshStatus(true, true)}>
            后台服务没有响应，点击重试
          </button>
        ) : (
          <span>
            <span className={`dot ${st ? "ok" : ""}`} />
            {st ? "后台服务正常" : "正在启动后台服务…"}
          </span>
        )}
        {w.job && (
          <span className="job" role="status">
            {w.job.stage}
            {typeof w.job.percent === "number" && (
              <>
                <progress max={100} value={w.job.percent} aria-label="任务进度" />
                {w.job.percent}%
              </>
            )}
          </span>
        )}
        {loops && (
          <button type="button" className="status-alert" onClick={() => w.setPanel("debug")}>
            {loopDevice ? `「${loopDevice}」` : "设备"}在反复重启
          </button>
        )}
      </div>
      <div className="row">
        <span title="每次复位、烧录或设备重启都会开始新的一轮，日志按轮次区分（Epoch）">
          第 {st?.session.epoch ?? 1} 轮
        </span>
        <button
          type="button"
          className="status-btn"
          title="从这里开始算新的一轮，方便对比操作前后的日志"
          disabled={w.mode === "demo"}
          onClick={() => void w.runAction("epoch", () => markRound(w))}
        >
          新起一轮
        </button>
        {isDesktop() && (
          <button
            type="button"
            className={`status-btn ${release ? "status-update" : ""}`}
            onClick={() => w.setSettings("about")}
          >
            {updateLabel({ current: info?.current ?? version, latest: release?.version, checking, failed: Boolean(checkError) })}
          </button>
        )}
      </div>
    </footer>
  );
}

/** 停靠在日志左边的面板，右边缘可以拖动改变宽度。 */
export function SidePanel({ title, onClose, onLeaveField, children }: {
  title: string;
  onClose: () => void;
  onLeaveField: () => void;
  children: ReactNode;
}) {
  const ref = useRef<HTMLElement>(null);
  useEffect(() => {
    try {
      const saved = Number(localStorage.getItem(WIDTH_KEY));
      if (saved) setWidth(saved);
    } catch {}
  }, []);
  const setWidth = (px: number) => {
    const next = Math.round(Math.min(560, Math.max(300, px)));
    ref.current?.style.setProperty("--panel-width", `${next}px`);
    return next;
  };
  const save = (px: number) => {
    try { localStorage.setItem(WIDTH_KEY, String(setWidth(px))); } catch {}
  };
  return (
    <aside ref={ref} className="side-panel" aria-label={title} onBlur={() => window.setTimeout(onLeaveField)}>
      <div className="panel-head">
        <h2>{title}</h2>
        <button type="button" className="btn quiet icon-btn" aria-label={`收起${title}`} onClick={onClose}>
          <Icon name="close" />
        </button>
      </div>
      <div className="panel-body">{children}</div>
      <div
        className="panel-resize"
        role="separator"
        aria-orientation="vertical"
        aria-label="调整面板宽度"
        tabIndex={0}
        onKeyDown={(e) => {
          const step = e.key === "ArrowLeft" ? -20 : e.key === "ArrowRight" ? 20 : 0;
          if (step && ref.current) save(ref.current.offsetWidth + step);
        }}
        onPointerDown={(e) => {
          e.preventDefault();
          e.currentTarget.setPointerCapture(e.pointerId);
        }}
        onPointerMove={(e) => {
          if (e.currentTarget.hasPointerCapture(e.pointerId) && ref.current) {
            setWidth(e.clientX - ref.current.getBoundingClientRect().left);
          }
        }}
        onPointerUp={() => ref.current && save(ref.current.offsetWidth)}
      />
    </aside>
  );
}

const WIDTH_KEY = "probedock.panelWidth";

async function resetTarget(w: Workbench) {
  await api.targetControl("reset", w.effectiveResetMode);
}

async function control(action: "halt" | "go") {
  await api.targetControl(action);
}

async function markRound(w: Workbench) {
  await api.markSession("manual");
  await w.refreshStatus(false, false);
}
