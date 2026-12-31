import type { Row } from "./types";

export interface TelemetrySample {
  id: number;
  ts: number;
  values: Record<string, number>;
}

export type TelemetryStreams = Map<string, { epoch?: number; leftover: Uint8Array }>;

export function collectTelemetryRows(rows: readonly Row[], streams: TelemetryStreams): TelemetrySample[] {
  const samples: TelemetrySample[] = [];
  for (const row of rows) {
    if (row.source === "SYS" || row.direction === "tx") continue;
    const stream = row.channel === undefined ? row.source : `${row.source}#${row.channel}`;
    const bytes = parseRawHexLogLine(row.text);
    if (!bytes) {
      streams.delete(stream);
      const values = extractTelemetrySamples(row.text);
      if (values) samples.push({ id: row.id, ts: row.ts, values });
      continue;
    }
    const previous = streams.get(stream);
    const { frames, leftover } = feedJustFloatBytes(
      previous && previous.epoch === row.epoch ? previous.leftover : new Uint8Array(0),
      [bytes]
    );
    if (leftover.length) streams.set(stream, { epoch: row.epoch, leftover });
    else streams.delete(stream);
    for (const frame of frames) {
      const values = Object.fromEntries(frame.map((value, i) => [`${stream}.jf${i}`, value]));
      samples.push({ id: row.id, ts: row.ts, values });
    }
  }
  return samples;
}

const FIREWATER_RE =
  /^\s*(?:([A-Za-z_][A-Za-z0-9_]{0,15})\s*:\s*)?(-?\d+(?:\.\d+)?(?:\s*,\s*-?\d+(?:\.\d+)?){1,15})\s*$/;

const KV_PAIR_RE =
  /(?:^|[\s,;])([A-Za-z][A-Za-z0-9_]{0,19})\s*[=:]\s*(-?\d+(?:\.\d+)?)(?=$|[\s,;]|(?:mV|mA|uA|Hz|kHz|ms|us|s|V|A|C|F|%|°))/gi;

/**
 * Extract numeric telemetry series from a plain text log line.
 * Supports FireWater CSV (`1.2,3.4,5.6` / `tag:1.2,3.4`) and key=value pairs (`vbus=12.1V temp=34.5`).
 */
export function extractTelemetrySamples(text: string): Record<string, number> | null {
  const trimmed = text.trim();
  if (!trimmed || trimmed.startsWith("HEX ") || trimmed.startsWith("=== EPOCH")) {
    return null;
  }
  // Skip build summary / SYS hex dump lines
  if (/^\s*TX\s+(RTT|UART)/i.test(trimmed) || /^SYM:/i.test(trimmed)) {
    return null;
  }

  const fw = FIREWATER_RE.exec(trimmed);
  if (fw) {
    const prefix = fw[1] ? `${fw[1]}.` : "ch";
    const parts = fw[2].split(",");
    const out: Record<string, number> = {};
    for (let i = 0; i < parts.length; i++) {
      const n = Number(parts[i].trim());
      if (!Number.isFinite(n)) return null;
      out[`${prefix}${i}`] = n;
    }
    return Object.keys(out).length > 0 ? out : null;
  }

  const out: Record<string, number> = {};
  let match: RegExpExecArray | null;
  KV_PAIR_RE.lastIndex = 0;
  let count = 0;
  while ((match = KV_PAIR_RE.exec(trimmed)) !== null && count < 12) {
    const key = match[1];
    const lowerKey = key.toLowerCase();
    // Skip log metadata / common non-signal keys
    if (lowerKey === "epoch" || lowerKey === "err" && match[2] === "0" && trimmed.includes("errors")) {
      continue;
    }
    const val = Number(match[2]);
    if (Number.isFinite(val)) {
      out[key] = val;
      count++;
    }
  }
  return count > 0 ? out : null;
}

/** Parse one `HEX AA BB CC | ascii` frame line back into raw bytes. */
export function parseRawHexLogLine(text: string): Uint8Array | null {
  const trimmed = text.trim();
  if (!trimmed.startsWith("HEX ")) {
    return null;
  }
  const pipeIdx = trimmed.indexOf("|");
  const hexPart = (pipeIdx >= 0 ? trimmed.slice(4, pipeIdx) : trimmed.slice(4)).trim();
  if (!hexPart) {
    return new Uint8Array(0);
  }
  const tokens = hexPart.split(/\s+/);
  const bytes = new Uint8Array(tokens.length);
  for (let i = 0; i < tokens.length; i++) {
    const val = Number.parseInt(tokens[i], 16);
    if (Number.isNaN(val) || val < 0 || val > 255) {
      return null;
    }
    bytes[i] = val;
  }
  return bytes;
}

const JUSTFLOAT_TAIL = [0x00, 0x00, 0x80, 0x7f];

/**
 * Incrementally decode VOFA+ JustFloat binary packets (`float32[] + 00 00 80 7F`)
 * spanning across one or more Raw HEX log lines.
 */
export function feedJustFloatBytes(
  prevLeftover: Uint8Array,
  chunks: Uint8Array[]
): { frames: number[][]; leftover: Uint8Array } {
  let total = prevLeftover.length;
  for (const c of chunks) total += c.length;
  if (total === 0) {
    return { frames: [], leftover: new Uint8Array(0) };
  }

  const buf = new Uint8Array(total);
  buf.set(prevLeftover, 0);
  let pos = prevLeftover.length;
  for (const c of chunks) {
    buf.set(c, pos);
    pos += c.length;
  }

  const view = new DataView(buf.buffer, buf.byteOffset, buf.byteLength);
  const frames: number[][] = [];
  let start = 0;

  for (let i = 0; i + 4 <= buf.length; i++) {
    if (
      buf[i] === JUSTFLOAT_TAIL[0] &&
      buf[i + 1] === JUSTFLOAT_TAIL[1] &&
      buf[i + 2] === JUSTFLOAT_TAIL[2] &&
      buf[i + 3] === JUSTFLOAT_TAIL[3]
    ) {
      const payloadLen = i - start;
      if (payloadLen >= 4 && payloadLen <= 64 && payloadLen % 4 === 0) {
        const vals: number[] = [];
        let ok = true;
        for (let off = start; off < i; off += 4) {
          const v = view.getFloat32(off, true);
          if (!Number.isFinite(v)) {
            ok = false;
            break;
          }
          vals.push(v);
        }
        if (ok && vals.length > 0) {
          frames.push(vals);
        }
      }
      start = i + 4;
      i += 3;
    }
  }

  let leftover = buf.slice(start);
  if (leftover.length > 4096) {
    leftover = leftover.slice(leftover.length - 256);
  }
  return { frames, leftover };
}

export interface SeriesSummary {
  name: string;
  count: number;
  last: number;
  min: number;
  max: number;
}

export interface ChannelPoint {
  index: number;
  value: number;
}

export function formatAxisNum(val: number): string {
  if (!Number.isFinite(val)) return "0";
  const abs = Math.abs(val);
  if (abs === 0) return "0";
  if (abs >= 1e6) return `${(val / 1e6).toFixed(2)}M`;
  if (abs >= 1e4) return `${(val / 1e3).toFixed(1)}k`;
  if (abs >= 100) return val.toFixed(1);
  if (abs >= 1) return val.toFixed(2);
  return val.toFixed(3);
}

/**
 * Collect finite values for `name` within `[startIdx, endIdx]`, extending one sample
 * before/after the viewport when available so sparse multi-line telemetry stays continuous.
 */
export function collectChannelPoints(
  samples: TelemetrySample[],
  startIdx: number,
  endIdx: number,
  name: string
): ChannelPoint[] {
  if (samples.length === 0) return [];
  const lo = Math.max(0, startIdx);
  const hi = Math.min(samples.length - 1, endIdx);

  let before: ChannelPoint | null = null;
  for (let i = lo - 1; i >= 0; i--) {
    const v = samples[i].values[name];
    if (v !== undefined && Number.isFinite(v)) {
      before = { index: i, value: v };
      break;
    }
  }

  const inWindow: ChannelPoint[] = [];
  for (let i = lo; i <= hi; i++) {
    const v = samples[i].values[name];
    if (v !== undefined && Number.isFinite(v)) {
      inWindow.push({ index: i, value: v });
    }
  }

  let after: ChannelPoint | null = null;
  for (let i = hi + 1; i < samples.length; i++) {
    const v = samples[i].values[name];
    if (v !== undefined && Number.isFinite(v)) {
      after = { index: i, value: v };
      break;
    }
  }

  // Only draw a viewport trace if there are points inside [lo, hi], OR both neighbors bridge across it.
  if (inWindow.length === 0 && (!before || !after)) {
    return [];
  }

  const pts: ChannelPoint[] = [];
  if (before) pts.push(before);
  pts.push(...inWindow);
  if (after) pts.push(after);
  return pts;
}

export function computeSeriesRange(values: number[]): { min: number; max: number } {
  let minY = Infinity;
  let maxY = -Infinity;
  for (const v of values) {
    if (Number.isFinite(v)) {
      if (v < minY) minY = v;
      if (v > maxY) maxY = v;
    }
  }
  if (!Number.isFinite(minY) || !Number.isFinite(maxY)) {
    return { min: -1, max: 1 };
  }
  if (Math.abs(maxY - minY) < 1e-6) {
    const delta = Math.max(1, Math.abs(minY) * 0.05);
    return { min: minY - delta, max: maxY + delta };
  }
  const pad = (maxY - minY) * 0.08;
  return { min: minY - pad, max: maxY + pad };
}

/** 一批同时到达的样本，最多向前摊开这么久；更长的间隔说明设备当时没有输出。 */
const MAX_BATCH_SPREAD_MS = 50;

/**
 * 为每个样本生成严格递增的时间坐标 (ms)。上位机按批读取，同一批样本的时间戳相同，
 * 直接作图会挤成一条竖线，因此把它们均匀摊开到上一个时间戳与本批时间戳之间。
 */
export function buildTimeAxis(samples: readonly TelemetrySample[]): Float64Array {
  const axis = new Float64Array(samples.length);
  let prev: number | null = null;
  let i = 0;
  while (i < samples.length) {
    const ts: number = prev === null ? samples[i].ts : Math.max(samples[i].ts, prev + 1e-3);
    let end = i + 1;
    while (end < samples.length && samples[end].ts <= ts) end++;
    const start: number = prev === null ? ts - 1 : Math.max(prev, ts - MAX_BATCH_SPREAD_MS);
    const count = end - i;
    for (let k = 0; k < count; k++) {
      axis[i + k] = start + ((k + 1) / count) * (ts - start);
    }
    prev = ts;
    i = end;
  }
  return axis;
}

/** 样本序号（可为小数）→ 横轴坐标；`axis` 为 null 表示直接以序号为横轴。 */
export function axisValueAt(axis: Float64Array | null, index: number): number {
  if (!axis || axis.length === 0) return index;
  const lo = Math.min(axis.length - 1, Math.max(0, Math.floor(index)));
  const hi = Math.min(axis.length - 1, lo + 1);
  return axis[lo] + (axis[hi] - axis[lo]) * Math.min(1, Math.max(0, index - lo));
}

/** `axisValueAt` 的反函数，用于把鼠标位置换算回样本序号。 */
export function axisIndexAt(axis: Float64Array | null, value: number): number {
  if (!axis || axis.length === 0) return value;
  const last = axis.length - 1;
  if (value <= axis[0]) return 0;
  if (value >= axis[last]) return last;
  let lo = 0;
  let hi = last;
  while (hi - lo > 1) {
    const mid = (lo + hi) >> 1;
    if (axis[mid] <= value) lo = mid;
    else hi = mid;
  }
  return lo + (value - axis[lo]) / Math.max(1e-9, axis[hi] - axis[lo]);
}

export function formatSpan(ms: number): string {
  if (ms >= 60_000) return `${(ms / 60_000).toFixed(1)} min`;
  if (ms >= 1000) return `${(ms / 1000).toFixed(2)} s`;
  return `${ms.toFixed(ms < 10 ? 2 : 0)} ms`;
}

export function clampViewWindow(
  total: number,
  start: number,
  end: number,
  minSpan = 4
): [number, number] {
  if (total <= 1) return [0, Math.max(0, total - 1)];
  const maxIdx = total - 1;
  const effMin = Math.min(minSpan, maxIdx);
  let s = Math.max(0, start);
  let e = Math.min(maxIdx, end);
  if (e - s < effMin) {
    const mid = (s + e) / 2;
    s = Math.max(0, mid - effMin / 2);
    e = Math.min(maxIdx, s + effMin);
    s = Math.max(0, e - effMin);
  }
  return [s, e];
}

export function summarizeTelemetrySeries(
  samples: TelemetrySample[]
): SeriesSummary[] {
  const map = new Map<string, SeriesSummary>();
  for (let i = 0; i < samples.length; i++) {
    const vals = samples[i].values;
    for (const k in vals) {
      if (!Object.prototype.hasOwnProperty.call(vals, k)) continue;
      const v = vals[k];
      const cur = map.get(k);
      if (!cur) {
        map.set(k, { name: k, count: 1, last: v, min: v, max: v });
      } else {
        cur.count++;
        cur.last = v;
        if (v < cur.min) cur.min = v;
        if (v > cur.max) cur.max = v;
      }
    }
  }
  return Array.from(map.values());
}

export function telemetryToCsv(samples: TelemetrySample[]): string {
  const names = summarizeTelemetrySeries(samples).map((s) => s.name);
  if (names.length === 0) return "";
  const header = ["id", "ts_ms", ...names].join(",");
  const rows = samples.map((s) => {
    const cols = names.map((n) => (n in s.values ? String(s.values[n]) : ""));
    return [s.id, s.ts, ...cols].join(",");
  });
  return [header, ...rows].join("\n");
}
