import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import {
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
  type TimeMode,
} from "./logUtils";
import type { Row } from "./types";
import { CopyButton } from "./ui";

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

export function RowTagBadges({ row, singleSource = false, paneDevice }: {
  row: Row;
  singleSource?: boolean;
  paneDevice?: string | null;
}) {
  const dir = rowDirection(row);
  const transport = rowTransport(row);
  const plain = singleSource && (transport === "UART" || (transport === "RTT" && !row.channel));
  const srcLower = transport.toLowerCase();
  const srcLabel = formatRowBadgeLabel(row);
  return (
    <span className="row-tags">
      {row.device && row.device !== paneDevice && <span className="device-badge">{row.device}</span>}
      {!plain && <span className={`src-badge ${srcLower}`}>{srcLabel}</span>}
      {dir === "tx" && <span className="dir-badge tx">发送</span>}
    </span>
  );
}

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
  singleSource,
  paneDevice,
  registerNode,
}: {
  row: Row;
  prevTs: number | null;
  timeMode: TimeMode;
  ansiEnabled: boolean;
  isFind: boolean;
  isActiveFind: boolean;
  singleSource: boolean;
  paneDevice: string | null | undefined;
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
      <RowTagBadges row={row} singleSource={singleSource} paneDevice={paneDevice} />
      <span className="msg-col">
        <AnsiText text={displayText} enabled={ansiEnabled} />
      </span>
    </div>
  );
});

export const LogStreamPane = React.memo(function LogStreamPane({
  title,
  header,
  singleSource = false,
  paneDevice,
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
  /** 栏目标题区：连接状态与按钮。省略时显示 title。 */
  header?: React.ReactNode;
  /** 整栏同一来源时不再逐行标注来源。 */
  singleSource?: boolean;
  /** 标题里已写明的芯片，它的日志不再逐行标注。 */
  paneDevice?: string | null;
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
        singleSource={singleSource}
        paneDevice={paneDevice}
        registerNode={registerNode}
      />
    );
  }

  return (
    <section className={`stream-pane ${wrapLines ? "" : "nowrap"}`} aria-label={title}>
      <div className="pane-header">
        <div className="row grow">{header ?? <strong>{title}</strong>}</div>
        <div className="row">
          {headerExtra}
          <span className="hint">{rows.length} 行</span>
          <CopyButton
            label="复制"
            className="btn quiet"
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
          <div className="pane-empty">{emptyHint}</div>
        ) : (
          <>
            {topSpacerH > 0 && <div style={{ height: `${topSpacerH}px` }} aria-hidden="true" />}
            {visibleItems}
            {botSpacerH > 0 && <div style={{ height: `${botSpacerH}px` }} aria-hidden="true" />}
          </>
        )}

        {userScrolledAway && (
          <button type="button" className="jump-latest" onClick={jumpToEdge}>
            回到最新
          </button>
        )}
      </div>
    </section>
  );
});
