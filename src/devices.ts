import type { AppConfig, Row } from "./types";

export interface DeviceAction {
  action: "add" | "switch" | "rename" | "remove";
  name: string;
  new_name?: string;
  current_name?: string;
}

const isEsp = (device: string | null | undefined) => /^esp32/i.test((device ?? "").trim());

/** 添加设备时的默认名称：按现有芯片猜测另一颗，用户可以改。 */
export function nextDeviceNames(
  config: Pick<AppConfig, "device">,
  existing: string[]
): { current: string; added: string } {
  const current = existing.length > 0 ? "" : isEsp(config.device) ? "主控 ESP32" : "STM32";
  const taken = new Set([...existing, current].map((n) => n.toLowerCase()));
  const added =
    ["主控 ESP32", "STM32"].find((n) => !taken.has(n.toLowerCase())) ??
    Array.from({ length: 99 }, (_, i) => `设备 ${i + 1}`).find((n) => !taken.has(n)) ??
    "新设备";
  return { current, added };
}

/** 日志里出现过的设备；少于两个时界面不需要标注。 */
export function devicesInRows(rows: Row[], known: string[]): string[] {
  const seen = new Set(known);
  for (const r of rows) if (r.device) seen.add(r.device);
  return Array.from(seen);
}

export function sameDevice(a: string | null | undefined, b: string | null | undefined): boolean {
  return (a ?? "").trim().toLowerCase() === (b ?? "").trim().toLowerCase();
}
