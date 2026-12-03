import type { AppConfig } from "./types";

const connectionKeys = [
  "device", "interface", "speed_khz", "probe_serial", "probe_backend",
  "rtt_mode", "rtt_telnet_port", "rtt_address", "rtt_framing",
  "uart_port", "uart_baud", "uart_data_bits", "uart_parity", "uart_stop_bits",
  "uart_flow_control", "uart_framing",
] as const satisfies readonly (keyof AppConfig)[];

export type ConnectionPreset = Pick<AppConfig, (typeof connectionKeys)[number]>;
export type BoardPreset = { name: string; connection: ConnectionPreset };
export const PRESET_KEY = "tracebench.boardPresets.v1";

export function captureConnection(config: AppConfig): ConnectionPreset {
  return Object.fromEntries(connectionKeys.map((key) => [key, config[key]])) as ConnectionPreset;
}

function isConnection(value: unknown): value is ConnectionPreset {
  if (!value || typeof value !== "object") return false;
  const c = value as Partial<ConnectionPreset>;
  const positiveInt = (n: unknown) => typeof n === "number" && Number.isSafeInteger(n) && n > 0;
  return [c.device, c.probe_serial, c.rtt_address, c.uart_port].every(
    (v) => v === null || typeof v === "string"
  ) && [c.interface, c.rtt_mode, c.uart_parity, c.uart_flow_control].every(
    (v) => typeof v === "string"
  ) && [c.probe_backend, c.rtt_framing, c.uart_framing].every(
    (v) => v === undefined || typeof v === "string"
  ) && positiveInt(c.speed_khz) && positiveInt(c.uart_baud) &&
    positiveInt(c.rtt_telnet_port) && c.rtt_telnet_port! <= 65535 &&
    positiveInt(c.uart_data_bits) && positiveInt(c.uart_stop_bits);
}

export function parsePresets(raw: string | null): BoardPreset[] {
  if (!raw) return [];
  try {
    const values: unknown = JSON.parse(raw);
    if (!Array.isArray(values)) return [];
    const seen = new Set<string>();
    return values.flatMap((v: Partial<BoardPreset> | null) => {
      if (!v || typeof v.name !== "string" || !isConnection(v.connection)) return [];
      const name = v.name.trim();
      const id = name.toLocaleLowerCase();
      if (!name || name.length > 40 || seen.has(id)) return [];
      seen.add(id);
      const c = v.connection;
      // Restore only connection fields, never project, firmware or command fields.
      return [{ name, connection: captureConnection(c as AppConfig) }];
    });
  } catch {
    return [];
  }
}

export function savePreset(
  previous: BoardPreset[], name: string, config: AppConfig, replaceName?: string
): BoardPreset[] {
  name = name.trim();
  if (!name || name.length > 40) throw new Error("请填写 1–40 个字符的预设名称");
  const connection = captureConnection(config);
  if (!isConnection(connection)) throw new Error("当前连接参数无效，请检查波特率和 RTT 端口");
  const index = replaceName === undefined ? -1 : previous.findIndex((p) => p.name === replaceName);
  if (replaceName !== undefined && index < 0) throw new Error("找不到要更新的预设");
  if (previous.some((p, i) => i !== index && p.name.toLocaleLowerCase() === name.toLocaleLowerCase())) {
    throw new Error("已有同名预设；可选择它后点击更新");
  }
  const entry = { name, connection };
  return index < 0 ? [...previous, entry] : previous.map((p, i) => i === index ? entry : p);
}
