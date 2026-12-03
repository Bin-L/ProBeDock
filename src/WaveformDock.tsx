import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { formatClock } from "./logUtils";
import {
  clampViewWindow,
  collectChannelPoints,
  computeSeriesRange,
  formatAxisNum,
  summarizeTelemetrySeries,
  telemetryToCsv,
  type TelemetrySample,
} from "./plotUtils";

const PLOT_COLORS = [
  "#38bdf8",
  "#34d399",
  "#f472b6",
  "#fbbf24",
  "#a78bfa",
  "#fb7185",
  "#2dd4bf",
  "#f97316",
];

type DragTool = "zoom" | "pan";
type ScaleMode = "independent" | "shared";

interface DragState {
  kind: "zoom" | "pan";
  startX: number;
  startY: number;
  curX: number;
  curY: number;
  baseStart: number;
  baseEnd: number;
  baseYRange: [number, number] | null;
}

export function WaveformDock({
  samples,
  onClear,
  onClose,
}: {
  samples: TelemetrySample[];
  onClear: () => void;
  onClose: () => void;
}) {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const [paused, setPaused] = useState(false);
  const [pausedAtCount, setPausedAtCount] = useState(0);
  const [followLive, setFollowLive] = useState(true);
  const [windowLen, setWindowLen] = useState<number>(160);
  const [xRange, setXRange] = useState<[number, number] | null>(null);
  const [yRange, setYRange] = useState<[number, number] | null>(null);
  const [dragTool, setDragTool] = useState<DragTool>("zoom");
  const [scaleMode, setScaleMode] = useState<ScaleMode>("independent");
  const [hiddenChannels, setHiddenChannels] = useState<Set<string>>(() => new Set());
  const [showTable, setShowTable] = useState(false);
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);
  const [dragRect, setDragRect] = useState<{ x1: number; y1: number; x2: number; y2: number } | null>(
    null
  );
  const dragRef = useRef<DragState | null>(null);
  const layoutRef = useRef({ leftPad: 56, rightPad: 14, topPad: 12, botPad: 18, plotW: 300, plotH: 140 });

  const stats = useMemo(() => summarizeTelemetrySeries(samples), [samples]);
  const allNames = useMemo(() => stats.slice(0, 12).map((s) => s.name), [stats]);
  const visibleNames = useMemo(
    () => allNames.filter((n) => !hiddenChannels.has(n)),
    [allNames, hiddenChannels]
  );

  // Compute current active [viewStart, viewEnd] in sample indices.
  const [viewStart, viewEnd] = useMemo<[number, number]>(() => {
    const n = samples.length;
    if (n <= 1) return [0, Math.max(0, n - 1)];
    if (!followLive && xRange) {
      return clampViewWindow(n, xRange[0], xRange[1], 3);
    }
    const anchor = paused ? Math.min(pausedAtCount, n) : n;
    const end = Math.max(0, anchor - 1);
    const span = windowLen <= 0 ? n : Math.min(windowLen, anchor);
    const start = Math.max(0, end - span + 1);
    return [start, end];
  }, [samples.length, followLive, xRange, paused, pausedAtCount, windowLen]);

  const pendingNewCount = paused ? Math.max(0, samples.length - pausedAtCount) : 0;

  // Map each visible channel to its current active Y range (per-channel or shared).
  const channelRanges = useMemo(() => {
    const map = new Map<string, { min: number; max: number }>();
    const lo = Math.floor(viewStart);
    const hi = Math.ceil(viewEnd);
    if (scaleMode === "shared") {
      if (yRange) {
        for (const name of visibleNames) {
          map.set(name, { min: yRange[0], max: yRange[1] });
        }
        return map;
      }
      const allVals: number[] = [];
      for (const name of visibleNames) {
        for (const pt of collectChannelPoints(samples, lo, hi, name)) {
          allVals.push(pt.value);
        }
      }
      const shared = computeSeriesRange(allVals);
      for (const name of visibleNames) map.set(name, shared);
      return map;
    }

    for (const name of visibleNames) {
      const pts = collectChannelPoints(samples, lo, hi, name);
      const base = computeSeriesRange(pts.map((p) => p.value));
      if (yRange && !followLive) {
        // Interpret shared relative yRange? Keep independent auto-fit crisp inside visible window.
        map.set(name, base);
      } else {
        map.set(name, base);
      }
    }
    return map;
  }, [samples, viewStart, viewEnd, visibleNames, scaleMode, yRange, followLive]);

  const togglePause = () => {
    if (paused) {
      setPaused(false);
      setFollowLive(true);
      setXRange(null);
      setYRange(null);
    } else {
      setPausedAtCount(samples.length);
      setPaused(true);
    }
  };

  const resetAutoFit = useCallback(() => {
    setPaused(false);
    setFollowLive(true);
    setXRange(null);
    setYRange(null);
  }, []);

  const toggleChannel = (name: string, isolate: boolean) => {
    setHiddenChannels((prev) => {
      if (isolate) {
        const othersHidden = allNames.filter((n) => n !== name).every((n) => prev.has(n));
        if (othersHidden && !prev.has(name)) {
          return new Set();
        }
        return new Set(allNames.filter((n) => n !== name));
      }
      const next = new Set(prev);
      if (next.has(name)) next.delete(name);
      else next.add(name);
      return next;
    });
  };

  // Non-passive wheel zoom/pan centered at mouse cursor.
  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const onWheel = (e: WheelEvent) => {
      if (samples.length < 2) return;
      e.preventDefault();
      const rect = canvas.getBoundingClientRect();
      const { leftPad, plotW } = layoutRef.current;
      const ratio = Math.min(1, Math.max(0, (e.clientX - rect.left - leftPad) / Math.max(1, plotW)));
      const span = Math.max(3, viewEnd - viewStart);

      if (e.shiftKey || Math.abs(e.deltaX) > Math.abs(e.deltaY)) {
        const delta = e.shiftKey ? e.deltaY : e.deltaX;
        const shift = (delta / 360) * span;
        const next = clampViewWindow(samples.length, viewStart + shift, viewEnd + shift, 3);
        setPaused((p) => {
          if (!p) setPausedAtCount(samples.length);
          return true;
        });
        setFollowLive(false);
        setXRange(next);
        return;
      }

      if (e.altKey && scaleMode === "shared") {
        const curShared = channelRanges.get(visibleNames[0] ?? "") ?? { min: -1, max: 1 };
        const factor = e.deltaY > 0 ? 1.2 : 1 / 1.2;
        const mid = (curShared.min + curShared.max) / 2;
        const half = ((curShared.max - curShared.min) / 2) * factor;
        setYRange([mid - half, mid + half]);
        return;
      }

      const factor = e.deltaY > 0 ? 1.25 : 1 / 1.25;
      const nextSpan = Math.min(samples.length - 1, Math.max(3, span * factor));
      const anchor = viewStart + span * ratio;
      const next = clampViewWindow(
        samples.length,
        anchor - nextSpan * ratio,
        anchor + nextSpan * (1 - ratio),
        3
      );
      setPaused((p) => {
        if (!p) setPausedAtCount(samples.length);
        return true;
      });
      setFollowLive(false);
      setXRange(next);
    };
    canvas.addEventListener("wheel", onWheel, { passive: false });
    return () => canvas.removeEventListener("wheel", onWheel);
  }, [samples.length, viewStart, viewEnd, scaleMode, channelRanges, visibleNames]);

  // Draw waveform grid, continuous multi-channel lines, markers, selection box & crosshair.
  useLayoutEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;
    const rect = canvas.getBoundingClientRect();
    const dpr = window.devicePixelRatio || 1;
    const w = Math.max(240, Math.floor(rect.width));
    const h = Math.max(120, Math.floor(rect.height));
    if (canvas.width !== w * dpr || canvas.height !== h * dpr) {
      canvas.width = w * dpr;
      canvas.height = h * dpr;
    }
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, w, h);

    if (samples.length < 2 || visibleNames.length === 0) {
      ctx.fillStyle = "#94a3b8";
      ctx.font = "12px sans-serif";
      ctx.fillText(
        visibleNames.length === 0 && allNames.length > 0
          ? "当前通道已被全部隐藏，请点击上方图例芯片重新显示。"
          : "等待数值遥测（支持 key=val，FireWater `1.2,3.4` 或 Raw HEX JustFloat 帧）…",
        14,
        h / 2
      );
      return;
    }

    const leftPad = 56;
    const rightPad = 14;
    const topPad = 12;
    const botPad = 18;
    const plotW = Math.max(40, w - leftPad - rightPad);
    const plotH = Math.max(40, h - topPad - botPad);
    layoutRef.current = { leftPad, rightPad, topPad, botPad, plotW, plotH };

    const primaryRange = channelRanges.get(visibleNames[0]) ?? { min: -1, max: 1 };

    // Grid + left Y-axis ticks (primary channel in independent mode, shared range in shared mode)
    ctx.strokeStyle = "rgba(148, 163, 184, 0.2)";
    ctx.lineWidth = 1;
    ctx.fillStyle = "#94a3b8";
    ctx.font = "10.5px monospace";
    for (let g = 0; g <= 4; g++) {
      const y = topPad + (plotH * g) / 4;
      ctx.beginPath();
      ctx.moveTo(leftPad, y);
      ctx.lineTo(leftPad + plotW, y);
      ctx.stroke();
      const val =
        primaryRange.max - ((primaryRange.max - primaryRange.min) * g) / 4;
      ctx.fillText(formatAxisNum(val), 4, y + 3.5);
    }

    // X ticks (start, mid, end sample timestamps)
    const loIdx = Math.max(0, Math.floor(viewStart));
    const hiIdx = Math.min(samples.length - 1, Math.ceil(viewEnd));
    const span = Math.max(1e-6, viewEnd - viewStart);
    ctx.fillText(`#${loIdx + 1} (${formatClock(samples[loIdx].ts)})`, leftPad, h - 4);
    if (hiIdx > loIdx) {
      const endText = `#${hiIdx + 1} (${formatClock(samples[hiIdx].ts)})`;
      const tw = ctx.measureText(endText).width;
      ctx.fillText(endText, Math.max(leftPad + 120, leftPad + plotW - tw), h - 4);
    }

    // Clip curves cleanly inside plot box
    ctx.save();
    ctx.beginPath();
    ctx.rect(leftPad, topPad, plotW, plotH);
    ctx.clip();

    const showDots = viewEnd - viewStart <= 75;
    visibleNames.forEach((name) => {
      const colorIdx = Math.max(0, allNames.indexOf(name));
      const color = PLOT_COLORS[colorIdx % PLOT_COLORS.length];
      const range = channelRanges.get(name) ?? primaryRange;
      const yr = Math.max(1e-9, range.max - range.min);
      const pts = collectChannelPoints(samples, loIdx, hiIdx, name);
      if (pts.length === 0) return;

      ctx.strokeStyle = color;
      ctx.fillStyle = color;
      ctx.lineWidth = 1.75;
      ctx.beginPath();
      pts.forEach((pt, idx) => {
        const x = leftPad + ((pt.index - viewStart) / span) * plotW;
        const y = topPad + plotH * (1 - (pt.value - range.min) / yr);
        if (idx === 0) ctx.moveTo(x, y);
        else ctx.lineTo(x, y);
      });
      ctx.stroke();

      if (showDots || pts.length === 1) {
        for (const pt of pts) {
          const x = leftPad + ((pt.index - viewStart) / span) * plotW;
          const y = topPad + plotH * (1 - (pt.value - range.min) / yr);
          ctx.beginPath();
          ctx.arc(x, y, pts.length === 1 ? 3.5 : 2.3, 0, Math.PI * 2);
          ctx.fill();
        }
      }
    });

    // Hover crosshair & highlighted points
    if (hoverIdx !== null && hoverIdx >= loIdx && hoverIdx <= hiIdx) {
      const cx = leftPad + ((hoverIdx - viewStart) / span) * plotW;
      ctx.strokeStyle = "rgba(148, 163, 184, 0.65)";
      ctx.setLineDash([3, 3]);
      ctx.beginPath();
      ctx.moveTo(cx, topPad);
      ctx.lineTo(cx, topPad + plotH);
      ctx.stroke();
      ctx.setLineDash([]);

      for (const name of visibleNames) {
        const val = samples[hoverIdx]?.values[name];
        if (val === undefined || !Number.isFinite(val)) continue;
        const colorIdx = Math.max(0, allNames.indexOf(name));
        const color = PLOT_COLORS[colorIdx % PLOT_COLORS.length];
        const range = channelRanges.get(name) ?? primaryRange;
        const yr = Math.max(1e-9, range.max - range.min);
        const cy = topPad + plotH * (1 - (val - range.min) / yr);
        ctx.fillStyle = color;
        ctx.beginPath();
        ctx.arc(cx, cy, 4, 0, Math.PI * 2);
        ctx.fill();
      }
    }

    // Box zoom rectangle overlay
    if (dragRect) {
      const rx = Math.min(dragRect.x1, dragRect.x2);
      const rw = Math.abs(dragRect.x2 - dragRect.x1);
      const ryDrag = Math.abs(dragRect.y2 - dragRect.y1);
      const zoomYActive = scaleMode === "shared" && rw >= 18 && ryDrag >= 28;
      const ry = zoomYActive ? Math.min(dragRect.y1, dragRect.y2) : topPad;
      const rh = zoomYActive ? ryDrag : plotH;
      ctx.fillStyle = "rgba(45, 212, 191, 0.16)";
      ctx.fillRect(rx, ry, rw, rh);
      ctx.strokeStyle = "#2dd4bf";
      ctx.lineWidth = 1;
      ctx.strokeRect(rx, ry, rw, rh);
    }

    ctx.restore();
  }, [samples, allNames, visibleNames, viewStart, viewEnd, channelRanges, hoverIdx, dragRect, scaleMode]);

  const onPointerDown = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (samples.length < 2 || e.button > 2) return;
    const rect = e.currentTarget.getBoundingClientRect();
    const x = e.clientX - rect.left;
    const y = e.clientY - rect.top;
    const usePan = e.button === 1 || e.button === 2 || e.shiftKey || dragTool === "pan";
    const curShared =
      scaleMode === "shared"
        ? channelRanges.get(visibleNames[0] ?? "") ?? { min: -1, max: 1 }
        : null;
    e.currentTarget.setPointerCapture(e.pointerId);
    dragRef.current = {
      kind: usePan ? "pan" : "zoom",
      startX: x,
      startY: y,
      curX: x,
      curY: y,
      baseStart: viewStart,
      baseEnd: viewEnd,
      baseYRange: curShared ? [curShared.min, curShared.max] : null,
    };
  };

  const onPointerMove = (e: React.PointerEvent<HTMLCanvasElement>) => {
    const rect = e.currentTarget.getBoundingClientRect();
    const x = e.clientX - rect.left;
    const y = e.clientY - rect.top;
    const { leftPad, plotW, topPad, plotH } = layoutRef.current;

    if (dragRef.current) {
      const st = dragRef.current;
      st.curX = x;
      st.curY = y;
      if (st.kind === "zoom") {
        setDragRect({
          x1: Math.max(leftPad, Math.min(leftPad + plotW, st.startX)),
          y1: Math.max(topPad, Math.min(topPad + plotH, st.startY)),
          x2: Math.max(leftPad, Math.min(leftPad + plotW, x)),
          y2: Math.max(topPad, Math.min(topPad + plotH, y)),
        });
      } else {
        const dx = x - st.startX;
        const span = Math.max(3, st.baseEnd - st.baseStart);
        const shiftIdx = -(dx / Math.max(1, plotW)) * span;
        const next = clampViewWindow(
          samples.length,
          st.baseStart + shiftIdx,
          st.baseEnd + shiftIdx,
          3
        );
        setPaused((p) => {
          if (!p) setPausedAtCount(samples.length);
          return true;
        });
        setFollowLive(false);
        setXRange(next);

        if (st.baseYRange && scaleMode === "shared") {
          const dy = y - st.startY;
          const ySpan = st.baseYRange[1] - st.baseYRange[0];
          const yShift = (dy / Math.max(1, plotH)) * ySpan;
          setYRange([st.baseYRange[0] + yShift, st.baseYRange[1] + yShift]);
        }
      }
      return;
    }

    if (samples.length >= 2 && x >= leftPad && x <= leftPad + plotW) {
      const frac = (x - leftPad) / Math.max(1, plotW);
      const idx = Math.round(viewStart + frac * (viewEnd - viewStart));
      setHoverIdx(Math.max(0, Math.min(samples.length - 1, idx)));
    } else {
      setHoverIdx(null);
    }
  };

  const onPointerUp = (e: React.PointerEvent<HTMLCanvasElement>) => {
    const st = dragRef.current;
    dragRef.current = null;
    setDragRect(null);
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId);
    }
    if (!st || st.kind !== "zoom") return;

    const { leftPad, plotW, topPad, plotH } = layoutRef.current;
    const dx = Math.abs(st.curX - st.startX);
    const dy = Math.abs(st.curY - st.startY);
    if (dx < 8 && dy < 8) return;

    const x1 = Math.max(0, Math.min(1, (Math.min(st.startX, st.curX) - leftPad) / Math.max(1, plotW)));
    const x2 = Math.max(0, Math.min(1, (Math.max(st.startX, st.curX) - leftPad) / Math.max(1, plotW)));
    const span = st.baseEnd - st.baseStart;
    if (dx >= 8 && span > 0) {
      const next = clampViewWindow(
        samples.length,
        st.baseStart + x1 * span,
        st.baseStart + x2 * span,
        3
      );
      setPaused((p) => {
        if (!p) setPausedAtCount(samples.length);
        return true;
      });
      setFollowLive(false);
      setXRange(next);
    }

    if (st.baseYRange && scaleMode === "shared" && dx >= 18 && dy >= 28) {
      const yTopFrac = Math.max(0, Math.min(1, (Math.min(st.startY, st.curY) - topPad) / Math.max(1, plotH)));
      const yBotFrac = Math.max(0, Math.min(1, (Math.max(st.startY, st.curY) - topPad) / Math.max(1, plotH)));
      const [yMin, yMax] = st.baseYRange;
      const ys = yMax - yMin;
      setYRange([yMax - yBotFrac * ys, yMax - yTopFrac * ys]);
    }
  };

  const exportCsv = () => {
    const csv = telemetryToCsv(samples);
    if (!csv) return;
    const blob = new Blob([csv], { type: "text/csv;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = `probedock-wave-${Date.now()}.csv`;
    a.click();
    URL.revokeObjectURL(url);
  };

  const hoverSample = hoverIdx !== null ? samples[hoverIdx] : null;

  return (
    <section className="wave-dock" aria-label="实时波形绘图">
      <div className="wave-head">
        <div className="wave-legend">
          <span className="status-pill">
            <span className={`dot ${paused ? "warn" : "ok"}`} />
            {paused
              ? `冻结看图${pendingNewCount > 0 ? ` · 后台+${pendingNewCount}` : ""}`
              : `实时 (${samples.length} 点)`}
          </span>
          {stats.slice(0, 12).map((s, idx) => {
            const hidden = hiddenChannels.has(s.name);
            const hVal = hoverSample?.values[s.name];
            const dispVal = hVal !== undefined && Number.isFinite(hVal) ? hVal : s.last;
            return (
              <button
                key={s.name}
                type="button"
                className={`wave-chip mono ${hidden ? "is-hidden" : ""}`}
                title="单击显/隐通道 · Alt+单击/双击单独隔离该曲线"
                onClick={(e) => toggleChannel(s.name, e.altKey)}
                onDoubleClick={() => toggleChannel(s.name, true)}
              >
                <span
                  className="wave-swatch"
                  style={{ background: PLOT_COLORS[idx % PLOT_COLORS.length] }}
                  aria-hidden="true"
                />
                <span>{s.name}:</span>
                <strong>{formatAxisNum(dispVal)}</strong>
              </button>
            );
          })}
        </div>

        <div className="toolbar-row">
          <div className="tablist" role="group" aria-label="鼠标拖拽模式">
            <button
              type="button"
              className="btn xs"
              aria-pressed={dragTool === "zoom"}
              onClick={() => setDragTool("zoom")}
              title="左键框选局部放大（Shift+拖拽平移）"
            >
              框选放大
            </button>
            <button
              type="button"
              className="btn xs"
              aria-pressed={dragTool === "pan"}
              onClick={() => setDragTool("pan")}
              title="左键拖拽左右平移（Shift+拖拽框选）"
            >
              拖动平移
            </button>
          </div>

          <button
            type="button"
            className="btn xs"
            aria-pressed={scaleMode === "independent"}
            onClick={() => {
              setScaleMode((m) => (m === "independent" ? "shared" : "independent"));
              setYRange(null);
            }}
            title="切换每条曲线独立满屏自适应 vs 全通道共享同一Y轴"
          >
            {scaleMode === "independent" ? "独立自适应" : "共享Y轴"}
          </button>

          <select
            className="compact-select xs"
            aria-label="可视采样点数"
            value={windowLen}
            onChange={(e) => {
              setWindowLen(Number(e.target.value));
              setFollowLive(true);
              setXRange(null);
            }}
          >
            <option value={80}>80 点</option>
            <option value={160}>160 点</option>
            <option value={400}>400 点</option>
            <option value={1000}>1000 点</option>
            <option value={0}>全部</option>
          </select>

          <button
            type="button"
            className="btn xs"
            disabled={followLive && !paused && !xRange && !yRange}
            onClick={resetAutoFit}
            title="回到最新波形并自适应量程（也可双击画布）"
          >
            自适应 1:1
          </button>

          <button
            type="button"
            className={`btn xs ${paused ? "primary" : ""}`}
            aria-pressed={paused}
            onClick={togglePause}
            title="暂停画面方便查看细节，后台持续采集不丢数"
          >
            {paused ? `继续跟随${pendingNewCount > 0 ? ` (+${pendingNewCount})` : ""}` : "暂停看图"}
          </button>

          <button
            type="button"
            className="btn xs"
            aria-pressed={showTable}
            onClick={() => setShowTable((v) => !v)}
          >
            统计表
          </button>
          <button
            type="button"
            className="btn xs"
            disabled={samples.length === 0}
            onClick={exportCsv}
          >
            导出 CSV
          </button>
          <button
            type="button"
            className="btn xs"
            onClick={() => {
              resetAutoFit();
              onClear();
            }}
          >
            清空
          </button>
          <button type="button" className="btn xs" onClick={onClose}>
            收起
          </button>
        </div>
      </div>

      <figure className="wave-figure">
        <canvas
          ref={canvasRef}
          className={`wave-canvas ${dragTool === "pan" ? "mode-pan" : "mode-zoom"}`}
          aria-label="实时多通道数值波形画布"
          onPointerDown={onPointerDown}
          onPointerMove={onPointerMove}
          onPointerUp={onPointerUp}
          onPointerLeave={() => {
            if (!dragRef.current) setHoverIdx(null);
          }}
          onDoubleClick={resetAutoFit}
          onContextMenu={(e) => e.preventDefault()}
        />
        <div className="wave-readout mono">
          <span>
            {hoverSample
              ? `游标 #${hoverIdx! + 1} · ${formatClock(hoverSample.ts)} · ${Object.entries(
                  hoverSample.values
                )
                  .map(([k, v]) => `${k}=${formatAxisNum(v)}`)
                  .join("  ")}`
              : "滚轮缩放X（Alt+滚轮缩放Y / Shift+滚轮平移） · 左键框选或平移 · 双击复位 · 单击图例隐/显"}
          </span>
          <span>
            Y模式: {scaleMode === "independent" ? "独立归一化（左轴为首条可见通道）" : "共享工程量纲"}
          </span>
        </div>
      </figure>

      {showTable && stats.length > 0 && (
        <table className="wave-stats-table mono">
          <caption className="visually-hidden">遥测通道实时统计数值表</caption>
          <thead>
            <tr>
              <th scope="col">通道</th>
              <th scope="col">样本数</th>
              <th scope="col">最新值</th>
              <th scope="col">最小值</th>
              <th scope="col">最大值</th>
            </tr>
          </thead>
          <tbody>
            {stats.map((s) => (
              <tr key={s.name}>
                <td>{s.name}</td>
                <td>{s.count}</td>
                <td>{s.last.toFixed(3)}</td>
                <td>{s.min.toFixed(3)}</td>
                <td>{s.max.toFixed(3)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </section>
  );
}
