import type { AppConfig, Row } from "./types";

export interface DeviceAction {
  action: "add" | "switch" | "rename" | "remove";
  name: string;
  new_name?: string;
  current_name?: string;
}

/** 乐鑫芯片：串口烧录，调试器按需接上。 */
export const isEsp = (device: string | null | undefined) => /^esp32/i.test((device ?? "").trim());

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

/** 暂停、运行、诊断按钮不可用的原因；可用时为 undefined。 */
export function coreDebugBlocked(s: {
  esp: boolean;
  probeConnected: boolean;
  multiDevice: boolean;
  probeDevice: string | null | undefined;
  activeDevice: string | null | undefined;
}): string | undefined {
  if (s.multiDevice && s.probeDevice && !sameDevice(s.probeDevice, s.activeDevice)) {
    return `调试器正连接「${s.probeDevice}」`;
  }
  return s.esp && !s.probeConnected
    ? "请先在日志区的「调试器」旁点「连接」。S3 / C3 / C6 等用芯片自带的 USB 口即可；只看日志和烧录不需要"
    : undefined;
}

export function sameDevice(a: string | null | undefined, b: string | null | undefined): boolean {
  return (a ?? "").trim().toLowerCase() === (b ?? "").trim().toLowerCase();
}
