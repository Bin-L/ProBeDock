import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { formatClock } from "./logUtils";
import {
  axisIndexAt,
  axisValueAt,
  buildTimeAxis,
  clampViewWindow,
  collectChannelPoints,
  computeSeriesRange,
  formatAxisNum,
  formatSpan,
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
type ScaleMode = "independent" | "stacked" | "shared";

interface DragState {
  kind: "zoom" | "pan";
  startX: number;
  startY: number;
  curX: number;
  curY: number;
  baseStart: number;
  baseEnd: number;
  baseAxis: Float64Array | null;
  baseYRange: [number, number] | null;
}

export function WaveformDock({
  samples,
  totalCount,
  onClear,
  onClose,
}: {
  samples: TelemetrySample[];
  totalCount?: number;
  onClear: () => void;
  onClose: () => void;
}) {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const [paused, setPaused] = useState(false);
  const [frozenSamples, setFrozenSamples] = useState<TelemetrySample[] | null>(null);
  const [pausedAtTotal, setPausedAtTotal] = useState(0);
  const [followLive, setFollowLive] = useState(true);
  const [windowLen, setWindowLen] = useState<number>(160);
  const [xRange, setXRange] = useState<[number, number] | null>(null);
  const [yRange, setYRange] = useState<[number, number] | null>(null);
  const [dragTool, setDragTool] = useState<DragTool>("zoom");
  const [scaleMode, setScaleMode] = useState<ScaleMode>("independent");
  const [timeAxis, setTimeAxis] = useState(true);
  const [hiddenChannels, setHiddenChannels] = useState<Set<string>>(() => new Set());
  const [hoveredChannel, setHoveredChannel] = useState<string | null>(null);
  const [showTable, setShowTable] = useState(false);
  const [hoverIdx, setHoverIdx] = useState<number | null>(null);
  const [dragRect, setDragRect] = useState<{ x1: number; y1: number; x2: number; y2: number } | null>(
    null
  );
  const dragRef = useRef<DragState | null>(null);
  const layoutRef = useRef({ leftPad: 56, rightPad: 14, topPad: 12, botPad: 18, plotW: 300, plotH: 140 });

  // While paused, freeze an immutable snapshot so ring-buffer eviction (.slice(-4000)) never shifts the graph.
  const plotSamples = frozenSamples ?? samples;
  const liveTotalCount = totalCount ?? samples.length;

  // 视图窗口始终用样本序号保存；时间轴模式只改变序号与横坐标之间的换算。
  const axis = useMemo(() => (timeAxis ? buildTimeAxis(plotSamples) : null), [timeAxis, plotSamples]);

  const stats = useMemo(() => summarizeTelemetrySeries(plotSamples), [plotSamples]);

  // Compute current active [viewStart, viewEnd] in sample indices.
  const [viewStart, viewEnd] = useMemo<[number, number]>(() => {
    const n = plotSamples.length;
    if (n <= 1) return [0, Math.max(0, n - 1)];
    if (!followLive && xRange) {
      return clampViewWindow(n, xRange[0], xRange[1], 3);
    }
    const end = Math.max(0, n - 1);
    const span = windowLen <= 0 ? n : Math.min(windowLen, n);
    const start = Math.max(0, end - span + 1);
    return [start, end];
  }, [plotSamples.length, followLive, xRange, windowLen]);

  // Hide one-shot log-line artifacts (count < 2 and absent from current viewport) once real series exist.
  const displayStats = useMemo(() => {
    const hasMulti = stats.some((s) => s.count >= 2);
    if (!hasMulti) return stats;
    const lo = Math.max(0, Math.floor(viewStart));
    const hi = Math.min(plotSamples.length - 1, Math.ceil(viewEnd));
    const inWinKeys = new Set<string>();
    for (let i = lo; i <= hi; i++) {
      for (const k of Object.keys(plotSamples[i].values)) {
        inWinKeys.add(k);
      }
    }
    return stats.filter((s) => s.count >= 2 || inWinKeys.has(s.name));
  }, [stats, plotSamples, viewStart, viewEnd]);

  const allNames = useMemo(() => displayStats.map((s) => s.name), [displayStats]);
  const visibleNames = useMemo(
    () => allNames.filter((n) => !hiddenChannels.has(n)),
    [allNames, hiddenChannels]
  );

  const pendingNewCount = paused ? Math.max(0, liveTotalCount - pausedAtTotal) : 0;

  // Collect per-channel points and stats in the current viewport once.
  const windowSeries = useMemo(() => {
    const lo = Math.floor(viewStart);
    const hi = Math.ceil(viewEnd);
    const map = new Map<
      string,
      { pts: ReturnType<typeof collectChannelPoints>; min: number; max: number; isFlat: boolean; range: { min: number; max: number } }
    >();
    for (const name of visibleNames) {
      const pts = collectChannelPoints(plotSamples, lo, hi, name);
      if (pts.length === 0) continue;
      let minV = Infinity;
      let maxV = -Infinity;
      for (const p of pts) {
        if (p.value < minV) minV = p.value;
        if (p.value > maxV) maxV = p.value;
      }
      const isFlat = Math.abs(maxV - minV) < 1e-6;
      const range = computeSeriesRange(pts.map((p) => p.value));
      map.set(name, { pts, min: minV, max: maxV, isFlat, range });
    }
    return map;
  }, [plotSamples, viewStart, viewEnd, visibleNames]);

  const activeVisibleNames = useMemo(
    () => visibleNames.filter((n) => windowSeries.has(n)),
    [visibleNames, windowSeries]
  );

  const primaryName =
    hoveredChannel && windowSeries.has(hoveredChannel)
      ? hoveredChannel
      : activeVisibleNames[0] ?? visibleNames[0] ?? "";

  // Map each visible channel to its current active Y range (per-channel or shared).
  const channelRanges = useMemo(() => {
    const map = new Map<string, { min: number; max: number }>();
    if (scaleMode === "shared") {
      if (yRange) {
        for (const name of visibleNames) {
          map.set(name, { min: yRange[0], max: yRange[1] });
        }
        return map;
      }
      const allVals: number[] = [];
      for (const name of activeVisibleNames) {
        const entry = windowSeries.get(name);
        if (entry) {
          for (const pt of entry.pts) allVals.push(pt.value);
        }
      }
      const shared = computeSeriesRange(allVals);
      for (const name of visibleNames) map.set(name, shared);
      return map;
    }

    for (const name of visibleNames) {
      const entry = windowSeries.get(name);
      if (entry) {
        map.set(name, entry.range);
      }
    }
    return map;
  }, [visibleNames, activeVisibleNames, windowSeries, scaleMode, yRange]);

  const stackedHeight = useMemo(() => {
    if (scaleMode !== "stacked") return 188;
    return Math.max(188, activeVisibleNames.length * 46 + 30);
  }, [scaleMode, activeVisibleNames.length]);

  const enterPause = useCallback(
    (nextRange?: [number, number] | null) => {
      if (!paused) {
        setFrozenSamples(samples);
        setPausedAtTotal(liveTotalCount);
        setPaused(true);
      }
      if (nextRange !== undefined) {
        setFollowLive(false);
        setXRange(nextRange);
      }
    },
    [paused, samples, liveTotalCount]
  );

  const resetAutoFit = useCallback(() => {
    setFrozenSamples(null);
    setPaused(false);
    setFollowLive(true);
    setXRange(null);
    setYRange(null);
  }, []);

  const togglePause = () => {
    if (paused) {
      resetAutoFit();
    } else {
      enterPause();
    }
  };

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
      if (plotSamples.length < 2) return;
      e.preventDefault();
      const rect = canvas.getBoundingClientRect();
      const { leftPad, plotW } = layoutRef.current;
      const ratio = Math.min(1, Math.max(0, (e.clientX - rect.left - leftPad) / Math.max(1, plotW)));
      const a0 = axisValueAt(axis, viewStart);
      const a1 = axisValueAt(axis, viewEnd);
      const span = Math.max(1e-6, a1 - a0);
      const toView = (from: number, to: number) =>
        clampViewWindow(plotSamples.length, axisIndexAt(axis, from), axisIndexAt(axis, to), 3);

      if (e.shiftKey || Math.abs(e.deltaX) > Math.abs(e.deltaY)) {
        const delta = e.shiftKey ? e.deltaY : e.deltaX;
        const bounds = [axisValueAt(axis, 0), axisValueAt(axis, plotSamples.length - 1)];
        // 平移到边界时保持窗口宽度不变。
        const shift = Math.min(bounds[1] - a1, Math.max(bounds[0] - a0, (delta / 360) * span));
        enterPause(toView(a0 + shift, a1 + shift));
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
      const nextSpan = span * factor;
      const anchor = a0 + span * ratio;
      const next = toView(anchor - nextSpan * ratio, anchor + nextSpan * (1 - ratio));
      enterPause(next);
    };
    canvas.addEventListener("wheel", onWheel, { passive: false });
    return () => canvas.removeEventListener("wheel", onWheel);
  }, [plotSamples.length, axis, viewStart, viewEnd, scaleMode, channelRanges, visibleNames, enterPause]);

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

    if (plotSamples.length < 2 || visibleNames.length === 0 || activeVisibleNames.length === 0) {
      ctx.fillStyle = "#94a3b8";
      ctx.font = "12px sans-serif";
      ctx.fillText(
        visibleNames.length === 0 && allNames.length > 0
          ? "当前通道已被全部隐藏，请点击上方图例芯片重新显示。"
          : visibleNames.length > 0
            ? "当前视图窗口内暂无所选通道的采样点（可切换「全部」或点「自适应 1:1」）。"
            : "等待数值遥测（支持 key=val，FireWater `1.2,3.4` 或 Raw HEX JustFloat 帧）…",
        14,
        h / 2
      );
      return;
    }

    const leftPad = scaleMode === "stacked" ? 76 : 56;
    const rightPad = scaleMode === "stacked" ? 14 : 88;
    const topPad = 12;
    const botPad = 18;
    const plotW = Math.max(40, w - leftPad - rightPad);
    const plotH = Math.max(40, h - topPad - botPad);
    layoutRef.current = { leftPad, rightPad, topPad, botPad, plotW, plotH };

    const loIdx = Math.max(0, Math.floor(viewStart));
    const hiIdx = Math.min(plotSamples.length - 1, Math.ceil(viewEnd));
    const axisStart = axisValueAt(axis, viewStart);
    const axisSpan = Math.max(1e-6, axisValueAt(axis, viewEnd) - axisStart);
    const xOf = (index: number) =>
      leftPad + ((axisValueAt(axis, index) - axisStart) / axisSpan) * plotW;
    const showDots = viewEnd - viewStart <= 75;
    const primaryRange = channelRanges.get(primaryName) ?? { min: -1, max: 1 };

    // X ticks (start, end sample timestamps)
    ctx.fillStyle = "#94a3b8";
    ctx.font = "10.5px monospace";
    ctx.fillText(`#${loIdx + 1} (${formatClock(plotSamples[loIdx].ts)})`, leftPad, h - 4);
    if (hiIdx > loIdx) {
      const endText = `#${hiIdx + 1} (${formatClock(plotSamples[hiIdx].ts)})`;
      const tw = ctx.measureText(endText).width;
      ctx.fillText(endText, Math.max(leftPad + 120, leftPad + plotW - tw), h - 4);
      if (axis && plotW > 420) {
        const mid = `⟷ ${formatSpan(axisSpan)}`;
        ctx.fillText(mid, leftPad + (plotW - ctx.measureText(mid).width) / 2, h - 4);
      }
    }

    if (scaleMode === "stacked") {
      const laneGap = 6;
      const laneTotalH = plotH / Math.max(1, activeVisibleNames.length);
      const laneInnerH = Math.max(18, laneTotalH - laneGap);

      // Vertical grid lines
      ctx.strokeStyle = "rgba(148, 163, 184, 0.14)";
      ctx.lineWidth = 1;
      for (let g = 1; g < 4; g++) {
        const gx = leftPad + (plotW * g) / 4;
        ctx.beginPath();
        ctx.moveTo(gx, topPad);
        ctx.lineTo(gx, topPad + plotH);
        ctx.stroke();
      }

      activeVisibleNames.forEach((name, laneIdx) => {
        const entry = windowSeries.get(name);
        if (!entry) return;
        const laneTop = topPad + laneIdx * laneTotalH;
        const laneBot = laneTop + laneInnerH;
        const colorIdx = Math.max(0, allNames.indexOf(name));
        const color = PLOT_COLORS[colorIdx % PLOT_COLORS.length];
        const isSpot = hoveredChannel === name;
        const dim = hoveredChannel !== null && !isSpot;

        ctx.save();
        ctx.globalAlpha = dim ? 0.28 : 1;

        // Subtle lane band + divider
        ctx.fillStyle = laneIdx % 2 === 0 ? "rgba(148, 163, 184, 0.04)" : "transparent";
        ctx.fillRect(leftPad, laneTop, plotW, laneInnerH);
        ctx.strokeStyle = "rgba(148, 163, 184, 0.18)";
        ctx.lineWidth = 1;
        ctx.beginPath();
        ctx.moveTo(leftPad, laneBot + laneGap * 0.5);
        ctx.lineTo(leftPad + plotW, laneBot + laneGap * 0.5);
        ctx.stroke();

        // Left track label & range
        const latestPt = entry.pts[entry.pts.length - 1];
        ctx.fillStyle = color;
        ctx.font = "600 10.5px monospace";
        ctx.fillText(name, 4, laneTop + 12);
        ctx.fillStyle = "#94a3b8";
        ctx.font = "10px monospace";
        ctx.fillText(formatAxisNum(latestPt.value), 4, laneTop + 24);
        ctx.fillText(
          entry.isFlat ? "平" : `${formatAxisNum(entry.min)}~${formatAxisNum(entry.max)}`,
          4,
          laneTop + 35
        );

        // Clip trace inside lane
        ctx.beginPath();
        ctx.rect(leftPad, laneTop + 1, plotW, Math.max(10, laneInnerH - 2));
        ctx.clip();

        const yr = Math.max(1e-9, entry.range.max - entry.range.min);
        ctx.strokeStyle = color;
        ctx.fillStyle = color;
        ctx.lineWidth = isSpot ? 2.4 : 1.7;
        ctx.beginPath();
        entry.pts.forEach((pt, idx) => {
          const x = xOf(pt.index);
          const y = entry.isFlat
            ? laneTop + laneInnerH * 0.5
            : laneTop + 3 + (laneInnerH - 6) * (1 - (pt.value - entry.range.min) / yr);
          if (idx === 0) ctx.moveTo(x, y);
          else ctx.lineTo(x, y);
        });
        ctx.stroke();

        if (showDots || entry.pts.length === 1) {
          for (const pt of entry.pts) {
            const x = xOf(pt.index);
            const y = entry.isFlat
              ? laneTop + laneInnerH * 0.5
              : laneTop + 3 + (laneInnerH - 6) * (1 - (pt.value - entry.range.min) / yr);
            ctx.beginPath();
            ctx.arc(x, y, 2.0, 0, Math.PI * 2);
            ctx.fill();
          }
        }
        ctx.restore();
      });

      // Shared hover crosshair across all tracks
      if (hoverIdx !== null && hoverIdx >= loIdx && hoverIdx <= hiIdx) {
        const cx = xOf(hoverIdx);
        ctx.strokeStyle = "rgba(148, 163, 184, 0.7)";
        ctx.setLineDash([3, 3]);
        ctx.beginPath();
        ctx.moveTo(cx, topPad);
        ctx.lineTo(cx, topPad + plotH);
        ctx.stroke();
        ctx.setLineDash([]);
      }
      return;
    }

    // Grid + left Y-axis ticks (hovered/primary channel in independent mode, shared range in shared mode)
    ctx.strokeStyle = "rgba(148, 163, 184, 0.2)";
    ctx.lineWidth = 1;
    ctx.fillStyle = hoveredChannel ? PLOT_COLORS[Math.max(0, allNames.indexOf(primaryName)) % PLOT_COLORS.length] : "#94a3b8";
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

    // Clip curves cleanly inside plot box
    ctx.save();
    ctx.beginPath();
    ctx.rect(leftPad, topPad, plotW, plotH);
    ctx.clip();

    // Stagger constant/flat curves across distinct vertical lanes in independent mode so none vanish behind another.
    const flatLaneFrac = new Map<string, number>();
    if (scaleMode === "independent") {
      const flatNames = activeVisibleNames.filter((n) => windowSeries.get(n)?.isFlat);
      if (flatNames.length > 1) {
        flatNames.forEach((n, idx) => {
          flatLaneFrac.set(n, 0.18 + ((idx + 0.5) / flatNames.length) * 0.64);
        });
      }
    }

    const computeY = (name: string, val: number) => {
      const flatFrac = flatLaneFrac.get(name);
      if (flatFrac !== undefined) {
        return topPad + plotH * flatFrac;
      }
      const range = channelRanges.get(name) ?? primaryRange;
      const yr = Math.max(1e-9, range.max - range.min);
      return topPad + plotH * (1 - (val - range.min) / yr);
    };

    // Draw hovered channel last on top so overlapping proportional series remain easy to inspect.
    const drawOrder = hoveredChannel
      ? [...activeVisibleNames.filter((n) => n !== hoveredChannel), ...(activeVisibleNames.includes(hoveredChannel) ? [hoveredChannel] : [])]
      : activeVisibleNames;

    const rightTags: { name: string; color: string; y: number; text: string }[] = [];
    drawOrder.forEach((name) => {
      const entry = windowSeries.get(name);
      if (!entry || entry.pts.length === 0) return;
      const colorIdx = Math.max(0, allNames.indexOf(name));
      const color = PLOT_COLORS[colorIdx % PLOT_COLORS.length];
      const isSpot = hoveredChannel === name;
      const dim = hoveredChannel !== null && !isSpot;

      ctx.save();
      ctx.globalAlpha = dim ? 0.2 : 1;
      ctx.strokeStyle = color;
      ctx.fillStyle = color;
      ctx.lineWidth = isSpot ? 2.6 : 1.75;
      ctx.beginPath();
      let lastY = topPad + plotH * 0.5;
      entry.pts.forEach((pt, idx) => {
        const x = xOf(pt.index);
        const y = computeY(name, pt.value);
        lastY = y;
        if (idx === 0) ctx.moveTo(x, y);
        else ctx.lineTo(x, y);
      });
      ctx.stroke();

      if (showDots || entry.pts.length === 1) {
        for (const pt of entry.pts) {
          const x = xOf(pt.index);
          const y = computeY(name, pt.value);
          ctx.beginPath();
          ctx.arc(x, y, entry.pts.length === 1 ? 3.5 : 2.3, 0, Math.PI * 2);
          ctx.fill();
        }
      }
      rightTags.push({
        name,
        color,
        y: lastY,
        text: `${name}=${formatAxisNum(entry.pts[entry.pts.length - 1].value)}`,
      });
      ctx.restore();
    });

    // Hover crosshair & highlighted points
    if (hoverIdx !== null && hoverIdx >= loIdx && hoverIdx <= hiIdx) {
      const cx = xOf(hoverIdx);
      ctx.strokeStyle = "rgba(148, 163, 184, 0.65)";
      ctx.setLineDash([3, 3]);
      ctx.beginPath();
      ctx.moveTo(cx, topPad);
      ctx.lineTo(cx, topPad + plotH);
      ctx.stroke();
      ctx.setLineDash([]);

      for (const name of activeVisibleNames) {
        const val = plotSamples[hoverIdx]?.values[name];
        if (val === undefined || !Number.isFinite(val)) continue;
        const colorIdx = Math.max(0, allNames.indexOf(name));
        const color = PLOT_COLORS[colorIdx % PLOT_COLORS.length];
        const cy = computeY(name, val);
        ctx.fillStyle = color;
        ctx.beginPath();
        ctx.arc(cx, cy, hoveredChannel === name ? 5 : 3.8, 0, Math.PI * 2);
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

    // Draw de-overlapped right-edge channel labels outside plot clip box so every active curve stays visible.
    rightTags.sort((a, b) => a.y - b.y);
    let prevLabelY = topPad + 6;
    ctx.font = "600 10px monospace";
    for (const tag of rightTags) {
      const clampedY = Math.min(topPad + plotH - 4, Math.max(prevLabelY, tag.y + 3));
      prevLabelY = clampedY + 12;
      const dim = hoveredChannel !== null && hoveredChannel !== tag.name;
      ctx.save();
      ctx.globalAlpha = dim ? 0.3 : 1;
      ctx.fillStyle = tag.color;
      ctx.fillText(tag.text, leftPad + plotW + 6, clampedY, Math.max(24, rightPad - 8));
      ctx.restore();
    }
  }, [plotSamples, axis, allNames, visibleNames, activeVisibleNames, windowSeries, primaryName, hoveredChannel, viewStart, viewEnd, channelRanges, hoverIdx, dragRect, scaleMode, stackedHeight]);

  const onPointerDown = (e: React.PointerEvent<HTMLCanvasElement>) => {
    if (plotSamples.length < 2 || e.button > 2) return;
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
      baseAxis: axis,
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
        const a0 = axisValueAt(st.baseAxis, st.baseStart);
        const a1 = axisValueAt(st.baseAxis, st.baseEnd);
        const min = axisValueAt(st.baseAxis, 0);
        const max = axisValueAt(st.baseAxis, plotSamples.length - 1);
        const wanted = -(dx / Math.max(1, plotW)) * (a1 - a0);
        const shift = Math.min(max - a1, Math.max(min - a0, wanted));
        const next = clampViewWindow(
          plotSamples.length,
          axisIndexAt(st.baseAxis, a0 + shift),
          axisIndexAt(st.baseAxis, a1 + shift),
          3
        );
        enterPause(next);

        if (st.baseYRange && scaleMode === "shared") {
          const dy = y - st.startY;
          const ySpan = st.baseYRange[1] - st.baseYRange[0];
          const yShift = (dy / Math.max(1, plotH)) * ySpan;
          setYRange([st.baseYRange[0] + yShift, st.baseYRange[1] + yShift]);
        }
      }
      return;
    }

    if (plotSamples.length >= 2 && x >= leftPad && x <= leftPad + plotW) {
      const frac = (x - leftPad) / Math.max(1, plotW);
      const a0 = axisValueAt(axis, viewStart);
      const a1 = axisValueAt(axis, viewEnd);
      const idx = Math.round(axisIndexAt(axis, a0 + frac * (a1 - a0)));
      setHoverIdx(Math.max(0, Math.min(plotSamples.length - 1, idx)));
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
    const a0 = axisValueAt(st.baseAxis, st.baseStart);
    const span = axisValueAt(st.baseAxis, st.baseEnd) - a0;
    if (dx >= 8 && span > 0) {
      const next = clampViewWindow(
        plotSamples.length,
        axisIndexAt(st.baseAxis, a0 + x1 * span),
        axisIndexAt(st.baseAxis, a0 + x2 * span),
        3
      );
      enterPause(next);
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
    const csv = telemetryToCsv(plotSamples);
    if (!csv) return;
    const blob = new Blob([csv], { type: "text/csv;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = `probedock-wave-${Date.now()}.csv`;
    a.click();
    URL.revokeObjectURL(url);
  };

  const hoverSample = hoverIdx !== null ? plotSamples[hoverIdx] : null;

  return (
    <section className="wave-dock" aria-label="实时波形绘图">
      <div className="wave-head">
        <div className="wave-legend">
          <span className="status-pill">
            <span className={`dot ${paused ? "warn" : "ok"}`} />
            {paused
              ? `冻结看图${pendingNewCount > 0 ? ` · 后台+${pendingNewCount}` : ""}`
              : `实时 (${plotSamples.length} 点)`}
          </span>
          {displayStats.map((s, idx) => {
            const hidden = hiddenChannels.has(s.name);
            const inWin = windowSeries.has(s.name);
            const hVal = hoverSample?.values[s.name];
            const dispVal = hVal !== undefined && Number.isFinite(hVal) ? hVal : s.last;
            return (
              <button
                key={s.name}
                type="button"
                className={`wave-chip mono ${hidden ? "is-hidden" : ""}`}
                style={{ opacity: !hidden && !inWin ? 0.55 : undefined }}
                title="悬停高亮对应曲线 · 单击显/隐通道 · Alt+单击单独隔离"
                onMouseEnter={() => setHoveredChannel(s.name)}
                onMouseLeave={() => setHoveredChannel((cur) => (cur === s.name ? null : cur))}
                onClick={(e) => toggleChannel(s.name, e.altKey)}
              >
                <span
                  className="wave-swatch"
                  style={{ background: PLOT_COLORS[idx % PLOT_COLORS.length] }}
                  aria-hidden="true"
                />
                <span>{s.name}:</span>
                <strong>{formatAxisNum(dispVal)}</strong>
                {!hidden && !inWin && <span className="hint-line">无窗口点</span>}
              </button>
            );
          })}
          {hiddenChannels.size > 0 && (
            <button
              type="button"
              className="btn xs"
              onClick={() => setHiddenChannels(new Set())}
              title="恢复显示所有隐藏的波形通道"
            >
              全显 ({allNames.length})
            </button>
          )}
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

          <div className="tablist" role="group" aria-label="多通道Y轴视图模式">
            {(
              [
                ["independent", "叠加", "每条曲线独立满屏自适应，平直线自动错开显示"],
                ["stacked", "分轨", "每个通道单独占一条水平示波器轨道，互不遮挡"],
                ["shared", "共享Y轴", "所有通道使用相同工程量纲Y轴"],
              ] as const
            ).map(([k, lbl, tip]) => (
              <button
                key={k}
                type="button"
                className="btn xs"
                aria-pressed={scaleMode === k}
                onClick={() => {
                  setScaleMode(k);
                  setYRange(null);
                }}
                title={tip}
              >
                {lbl}
              </button>
            ))}
          </div>

          <button
            type="button"
            className="btn xs"
            aria-pressed={timeAxis}
            onClick={() => setTimeAxis((v) => !v)}
            title="时间轴：横向间距反映真实时间，断流会显示为空档；关闭后每个样本等距排列"
          >
            {timeAxis ? "时间轴" : "序号轴"}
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
            disabled={plotSamples.length === 0}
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
        <div className="wave-canvas-scroll">
          <canvas
            ref={canvasRef}
            className={`wave-canvas ${dragTool === "pan" ? "mode-pan" : "mode-zoom"}`}
            style={{ height: `${stackedHeight}px` }}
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
        </div>
        <div className="wave-readout mono">
          <span>
            {hoverSample
              ? `游标 #${hoverIdx! + 1} · ${formatClock(hoverSample.ts)} · ${Object.entries(
                  hoverSample.values
                )
                  .map(([k, v]) => `${k}=${formatAxisNum(v)}`)
                  .join("  ")}`
              : "滚轮缩放X（Shift+滚轮平移） · 左键框选/平移 · 悬停图例芯片高亮单条曲线 · 双击复位"}
          </span>
          <span>
            视图:{" "}
            {scaleMode === "stacked"
              ? `分轨 (${activeVisibleNames.length} 轨)`
              : scaleMode === "independent"
                ? `叠加自适应 (左轴: ${primaryName || "-"})`
                : "共享工程量纲"}
          </span>
        </div>
      </figure>

      {showTable && displayStats.length > 0 && (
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
            {displayStats.map((s) => (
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
