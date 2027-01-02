import type { Direction, Row, Source } from "./types";

export type ViewMode = "split" | "unified" | "rtt" | "uart";
export type TimeMode = "abs" | "delta" | "both";
export type SeverityLevel = "ERROR" | "WARN" | "INFO";

export interface AnsiSegment {
  text: string;
  fg?: string;
  bg?: string;
  bold?: boolean;
  dim?: boolean;
}

export interface MacroChip {
  id: string;
  label: string;
  target: "rtt" | "uart";
  mode: "utf8" | "hex";
  ending: "lf" | "crlf" | "cr" | "none";
  payload: string;
  builtin?: boolean;
}

export interface LogFilterOptions {
  sourceFilter?: "ALL" | Source;
  channelFilter?: string;
  epochFilter?: string;
  /** 只看某个设备；没有标注设备的行（如会话标记）始终保留。 */
  deviceFilter?: string;
  severity?: "ALL" | "WARN+" | "ERROR";
  query?: string;
  exclude?: string;
  useRegex?: boolean;
  keepEpochBanners?: boolean;
  /** 限定某一路数据时仍显示系统事件（连接、掉线、崩溃符号等），文本与级别过滤照常生效。 */
  includeSystem?: boolean;
  hideEmpty?: boolean;
}

const ANSI_FG_COLORS: Record<number, string> = {
  30: "black",
  31: "red",
  32: "green",
  33: "yellow",
  34: "blue",
  35: "magenta",
  36: "cyan",
  37: "white",
  90: "bright-black",
  91: "bright-red",
  92: "bright-green",
  93: "bright-yellow",
  94: "bright-blue",
  95: "bright-magenta",
  96: "bright-cyan",
  97: "bright-white",
};

const ANSI_BG_COLORS: Record<number, string> = {
  40: "black",
  41: "red",
  42: "green",
  43: "yellow",
  44: "blue",
  45: "magenta",
  46: "cyan",
  47: "white",
  100: "bright-black",
  101: "bright-red",
  102: "bright-green",
  103: "bright-yellow",
  104: "bright-blue",
  105: "bright-magenta",
  106: "bright-cyan",
  107: "bright-white",
};

export function isEpochBanner(row: Row): boolean {
  return row.source === "SYS" && row.text.startsWith("===") && row.text.endsWith("===");
}

export function levelOf(row: Row): SeverityLevel {
  if (/\b(error|err|fail(?:ed|ure)?|fatal|hardfault|assert)\b/i.test(row.text)) {
    return "ERROR";
  }
  if (/\bwarn(?:ing)?\b|连接中断|未就绪|不可用|阻塞|TIMEOUT|timed out/i.test(row.text)) {
    return "WARN";
  }
  return "INFO";
}

export function formatClock(ts: number): string {
  const d = new Date(ts);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  const ss = String(d.getSeconds()).padStart(2, "0");
  const ms = String(d.getMilliseconds()).padStart(3, "0");
  return `${hh}:${mm}:${ss}.${ms}`;
}

export function formatDeltaMs(curTs: number, prevTs: number | null): string {
  if (prevTs === null) return "0ms";
  const diff = curTs - prevTs;
  if (Math.abs(diff) < 1000) {
    return `${diff >= 0 ? "+" : ""}${diff}ms`;
  }
  if (Math.abs(diff) < 60_000) {
    return `${diff >= 0 ? "+" : ""}${(diff / 1000).toFixed(2)}s`;
  }
  return `${diff >= 0 ? "+" : ""}${(diff / 60_000).toFixed(1)}m`;
}

export function parseAnsiSegments(input: string): AnsiSegment[] {
  if (!input.includes("\x1b")) {
    return [{ text: input }];
  }
  const out: AnsiSegment[] = [];
  // Matches SGR CSI (\x1b[...m) and silently drops unsupported CSI/OSC sequences.
  const csi = /\x1b\[([0-9;]*)([A-Za-z])/g;
  let last = 0;
  let fg: string | undefined;
  let bg: string | undefined;
  let bold = false;
  let dim = false;

  for (const match of input.matchAll(csi)) {
    const idx = match.index ?? 0;
    if (idx > last) {
      out.push({
        text: input.slice(last, idx),
        fg,
        bg,
        bold: bold || undefined,
        dim: dim || undefined,
      });
    }
    last = idx + match[0].length;
    if (match[2] !== "m") continue;
    const rawParams = match[1].trim();
    const codes = rawParams ? rawParams.split(";").map((s) => Number.parseInt(s || "0", 10)) : [0];
    for (const c of codes) {
      if (Number.isNaN(c) || c === 0) {
        fg = undefined;
        bg = undefined;
        bold = false;
        dim = false;
      } else if (c === 1) {
        bold = true;
      } else if (c === 2) {
        dim = true;
      } else if (c === 22) {
        bold = false;
        dim = false;
      } else if (c === 39) {
        fg = undefined;
      } else if (c === 49) {
        bg = undefined;
      } else if (ANSI_FG_COLORS[c]) {
        fg = ANSI_FG_COLORS[c];
      } else if (ANSI_BG_COLORS[c]) {
        bg = ANSI_BG_COLORS[c];
      }
    }
  }
  if (last < input.length) {
    out.push({
      text: input.slice(last),
      fg,
      bg,
      bold: bold || undefined,
      dim: dim || undefined,
    });
  }
  return out.length ? out : [{ text: "" }];
}

export function buildMatcher(
  pattern: string,
  useRegex: boolean
): { ok: true; test: (text: string) => boolean } | { ok: false; error: string } {
  const trimmed = pattern.trim();
  if (!trimmed) {
    return { ok: true, test: () => true };
  }
  if (useRegex) {
    try {
      const rx = new RegExp(trimmed, "i");
      return { ok: true, test: (t) => rx.test(t) };
    } catch (e) {
      return { ok: false, error: e instanceof Error ? e.message : "无效正则" };
    }
  }
  const needle = trimmed.toLowerCase();
  return { ok: true, test: (t) => t.toLowerCase().includes(needle) };
}

const TX_PREFIX_RE = /^\s*TX\s+(?:UART|RTT(?:#\d+)?)\s*(?:\(\d+B\))?:?\s*/i;
const TX_UART_RE = /^\s*TX\s+UART(?:\s|\(|:)/i;
const TX_RTT_RE = /^\s*TX\s+RTT(?:#\d+)?(?:\s|\(|:)/i;

export function rowDirection(r: Row): Direction | null {
  if (r.direction === "tx" || r.direction === "rx") {
    return r.direction;
  }
  if (r.source === "SYS" && TX_PREFIX_RE.test(r.text)) {
    return "tx";
  }
  if (r.source === "RTT" || r.source === "UART" || r.source === "SWO") {
    return "rx";
  }
  return null;
}

export function rowTransport(r: Row): Source {
  if (r.source === "SYS" && rowDirection(r) === "tx") {
    const chUpper = r.channel_name?.toUpperCase() ?? "";
    if (chUpper === "UART" || TX_UART_RE.test(r.text)) {
      return "UART";
    }
    if (chUpper.startsWith("RTT") || TX_RTT_RE.test(r.text)) {
      return "RTT";
    }
  }
  return r.source;
}

export function formatRowBadgeLabel(r: Row): string {
  const transport = rowTransport(r);
  if (transport === "RTT" && r.channel !== undefined) {
    return `RTT#${r.channel}`;
  }
  return transport;
}

export function formatRowDisplayText(r: Row, textOverride?: string): string {
  const raw = textOverride ?? r.text;
  if (rowDirection(r) === "tx") {
    return raw.replace(TX_PREFIX_RE, "");
  }
  return raw;
}

export function formatLogCopyLine(r: Row): string {
  const badge = formatRowBadgeLabel(r);
  const dir = rowDirection(r);
  const source = r.device ? `${r.device} ${badge}` : badge;
  const tag = dir ? `${source} ${dir.toUpperCase()}` : source;
  return `[${formatClock(r.ts)}] [${tag}] ${formatRowDisplayText(r)}`;
}

export function filterRows(
  rows: Row[],
  opts: LogFilterOptions
): { rows: Row[]; filterError: string } {
  const inc = buildMatcher(opts.query ?? "", Boolean(opts.useRegex));
  if (!inc.ok) return { rows, filterError: `过滤正则无效：${inc.error}` };

  const excPattern = (opts.exclude ?? "").trim();
  const exc = excPattern ? buildMatcher(excPattern, Boolean(opts.useRegex)) : null;
  if (exc && !exc.ok) return { rows, filterError: `排除正则无效：${exc.error}` };

  const targetEpoch = opts.epochFilter && opts.epochFilter !== "ALL" ? Number(opts.epochFilter) : null;
  const targetChannel =
    opts.channelFilter && opts.channelFilter !== "ALL" ? Number(opts.channelFilter) : null;

  const targetDevice = opts.deviceFilter && opts.deviceFilter !== "ALL" ? opts.deviceFilter : null;
  const hasTextFilter = Boolean((opts.query ?? "").trim() || excPattern);
  const filtered = rows.filter((r) => {
    const transport = rowTransport(r);
    if (opts.sourceFilter && opts.sourceFilter !== "ALL" && transport !== opts.sourceFilter) {
      const systemEvent = opts.includeSystem && transport === "SYS";
      if (!systemEvent && !(opts.keepEpochBanners && isEpochBanner(r) && !hasTextFilter)) {
        return false;
      }
    }
    if (targetDevice !== null && r.device && r.device !== targetDevice) {
      return false;
    }
    if (targetEpoch !== null && (r.epoch ?? 1) !== targetEpoch) {
      return false;
    }
    if (targetChannel !== null && transport === "RTT" && r.channel !== targetChannel) {
      return false;
    }
    if (isEpochBanner(r) && opts.keepEpochBanners && !hasTextFilter && opts.severity === "ALL") {
      return true;
    }
    if (opts.severity === "ERROR" && levelOf(r) !== "ERROR") return false;
    if (opts.severity === "WARN+" && levelOf(r) === "INFO") return false;
    if (opts.hideEmpty && !r.text.trim()) return false;
    if ((opts.query ?? "").trim() && !inc.test(r.text)) return false;
    if (exc && exc.ok && exc.test(r.text)) return false;
    return true;
  });

  return { rows: filtered, filterError: "" };
}

export function findMatchIndices(
  rows: Row[],
  findText: string,
  useRegex: boolean
): { indices: number[]; error: string } {
  const trimmed = findText.trim();
  if (!trimmed) return { indices: [], error: "" };
  const m = buildMatcher(trimmed, useRegex);
  if (!m.ok) return { indices: [], error: m.error };
  const indices: number[] = [];
  for (let i = 0; i < rows.length; i += 1) {
    if (m.test(rows[i].text)) indices.push(i);
  }
  return { indices, error: "" };
}

export const DEFAULT_MACROS: MacroChip[] = [
  { id: "m-help", label: "help", target: "rtt", mode: "utf8", ending: "crlf", payload: "help", builtin: true },
  { id: "m-ver", label: "version", target: "rtt", mode: "utf8", ending: "crlf", payload: "version", builtin: true },
  { id: "m-stat", label: "status", target: "rtt", mode: "utf8", ending: "crlf", payload: "status", builtin: true },
  { id: "m-at", label: "AT", target: "uart", mode: "utf8", ending: "crlf", payload: "AT", builtin: true },
  { id: "m-ping", label: "PING HEX", target: "uart", mode: "hex", ending: "none", payload: "AA 55 01 0D 0A", builtin: true },
];
