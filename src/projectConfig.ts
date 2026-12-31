import type { AppConfig } from "./types";

export interface ProjectTargetChoice {
  name: string;
  device?: string | null;
}

/** 用于判断是否同一个工程；Windows 路径不区分大小写，也可能混用斜杠。 */
export function normalizeProjectPath(path: string | null | undefined): string {
  return (path ?? "").trim().replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
}

/**
 * 解析工程后需要写回表单的字段。
 * `ownerPath` 是当前表单其余字段所属的工程：换了工程时，目标、芯片、RTT 地址、SVD、独立固件
 * 都属于旧工程，必须清空或改用新工程声明的值。
 */
export function projectPatch(
  cfg: AppConfig,
  ownerPath: string | null,
  projectPath: string,
  targets: ProjectTargetChoice[],
  presets: string[] = [],
  keepFirmware = false
): Partial<AppConfig> {
  const switched = normalizeProjectPath(ownerPath) !== normalizeProjectPath(projectPath);
  const first = targets[0];
  if (switched) {
    return {
      project_path: projectPath,
      target_name: first?.name ?? null,
      device: first?.device || null,
      rtt_address: null,
      svd_path: null,
      ...(keepFirmware ? {} : { custom_firmware_path: null }),
    };
  }
  const current = cfg.target_name ?? "";
  const chosen = targets.find((t) => t.name.toLowerCase() === current.toLowerCase());
  const isPreset = presets.includes(current.split("::")[0]);
  return {
    project_path: projectPath,
    target_name: chosen || isPreset ? cfg.target_name : (first?.name ?? cfg.target_name),
    device: cfg.device || (chosen ?? first)?.device || null,
  };
}

/** MCP 客户端需要 trace-capture.exe 的绝对路径；采集服务也可能由 ProbeDock.exe 内置兜底运行。 */
export function mcpCommandPath(exePath: string | null | undefined): string {
  if (!exePath) return "D:\\ProbeDock\\trace-capture.exe";
  const cut = Math.max(exePath.lastIndexOf("\\"), exePath.lastIndexOf("/"));
  const name = exePath.slice(cut + 1);
  if (/^trace-capture(\.exe)?$/i.test(name)) return exePath;
  return `${exePath.slice(0, cut + 1)}trace-capture.exe`;
}
