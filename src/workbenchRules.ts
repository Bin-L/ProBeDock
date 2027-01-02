import type { ViewMode } from "./logUtils";

/** 单颗乐鑫芯片只有串口日志，其余情况调试器和串口并排看。 */
export function defaultViewMode(espChip: boolean, multiDevice: boolean): ViewMode {
  return espChip && !multiDevice ? "uart" : "split";
}

/** 只有一条链路打开时，发送目标跟着它走；两条都开或都没开时保持用户的选择。 */
export function defaultTxTarget(current: "rtt" | "uart", rttOpen: boolean, uartOpen: boolean): "rtt" | "uart" {
  if (rttOpen === uartOpen) return current;
  return uartOpen ? "uart" : "rtt";
}

/** 出错的通知多停一会儿，来得及看完原因。 */
export function toastDuration(kinds: string[]): number {
  return kinds.includes("err") ? 12000 : kinds.includes("warn") ? 6000 : 3500;
}

/** 路径只显示文件名；目录工程显示目录名。 */
export function baseName(path: string | null | undefined): string {
  return (path ?? "").replace(/[\\/]+$/, "").split(/[\\/]/).pop() ?? "";
}

/** 各 AI 工具的接入方式，路径按本机实际位置填好。 */
export function mcpSnippets(command: string): { claude: string; codex: string; json: string } {
  return {
    claude: `claude mcp add probedock -s user -- "${command}" --mcp`,
    codex: `[mcp_servers.probedock]\ncommand = '${command}'\nargs = ["--mcp"]`,
    json: JSON.stringify({ mcpServers: { probedock: { command, args: ["--mcp"] } } }, null, 2),
  };
}

/** 状态栏里的版本与更新状态，任何时候都说明清楚。 */
export function updateLabel(s: {
  current: string;
  latest: string | undefined;
  checking: boolean;
  failed: boolean;
}): string {
  const version = `v${s.current}`;
  if (s.latest) return `${version} · 可更新到 ${s.latest}`;
  if (s.checking) return `${version} · 正在检查`;
  if (s.failed) return `${version} · 检查更新失败`;
  return `${version} · 已是最新`;
}
