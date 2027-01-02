import type { DeviceAction } from "./devices";
import type {
  AppConfig,
  BuildResult,
  DaemonStatus,
  DecodedRegisterValue,
  FlashResult,
  KeilProjectInfo,
  LogPage,
  SessionFileSummary,
  SessionReadPage,
  SkippedRegister,
  SerialPortInfo,
  SvdPeripheralSummary,
  TargetDiagnosis,
  UnifiedProjectInfo,
  UpdateInfo,
} from "./types";

type Desktop = { core: { invoke<T>(name: string, args?: object): Promise<T> } };
declare global {
  interface Window {
    __TAURI__?: Desktop;
  }
}

let requestDevice: string | null = null;
/** 直接操作硬件的请求都带上当前设备，由后台核对，避免误操作另一颗芯片。 */
export function setRequestDevice(name: string | null | undefined): void {
  requestDevice = name || null;
}

export const isDesktop = (): boolean => Boolean(window.__TAURI__);

const browserAccessKey = "probedock.httpAccess";
const browserHostedByCapture = () =>
  location.protocol === "http:" &&
  (location.hostname === "127.0.0.1" || location.hostname === "localhost") &&
  location.port === "37651";

function readBrowserAccess(): string | null {
  if (!browserHostedByCapture() || isDesktop()) return null;
  const access = new URLSearchParams(location.hash.slice(1)).get("access");
  if (access && /^[a-f0-9]{64}$/i.test(access)) {
    history.replaceState(history.state, "", location.pathname + location.search);
    try { sessionStorage.setItem(browserAccessKey, access); } catch {}
    return access;
  }
  try { return sessionStorage.getItem(browserAccessKey); } catch { return null; }
}

let browserAccess = typeof window === "undefined" ? null : readBrowserAccess();
if (typeof window !== "undefined" && browserHostedByCapture() && !isDesktop()) {
  window.addEventListener("hashchange", () => {
    if (new URLSearchParams(location.hash.slice(1)).has("access")) {
      browserAccess = readBrowserAccess();
    }
  });
}

async function httpJson<T>(url: string, init?: RequestInit, timeoutMs = 10000): Promise<T> {
  if (!isDesktop() && !browserHostedByCapture()) {
    throw new Error("请启动采集服务并打开 http://127.0.0.1:37651");
  }
  const headers = new Headers(init?.headers);
  if ((init?.method ?? "GET").toUpperCase() !== "GET") {
    if (!browserAccess) {
      throw new Error("请运行 trace-capture --browser-url，并用输出的地址打开浏览器工作台。");
    }
    headers.set("Authorization", "Bearer " + browserAccess);
    headers.set("Content-Type", "application/json");
  }
  const resp = await fetch(url, {
    cache: "no-store",
    signal: AbortSignal.timeout(timeoutMs),
    ...init,
    headers,
  });
  const data = await resp.json().catch(() => ({}));
  if (!resp.ok) {
    throw new Error((data as { error?: string }).error || `HTTP ${resp.status}`);
  }
  return data as T;
}

export const api = {
  async ensureDaemon(): Promise<DaemonStatus> {
    if (isDesktop()) return window.__TAURI__!.core.invoke<DaemonStatus>("daemon_ensure");
    return httpJson<DaemonStatus>("/api/status");
  },

  async getStatus(autoStart = true, refresh = false): Promise<DaemonStatus> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke<DaemonStatus>("get_status", { autoStart, refresh });
    }
    return httpJson<DaemonStatus>(refresh ? "/api/status?refresh=1" : "/api/status");
  },

  async listSerialPorts(): Promise<{ ports: SerialPortInfo[] }> {
    if (isDesktop()) return window.__TAURI__!.core.invoke("list_serial_ports");
    return httpJson("/api/ports", undefined, 4000);
  },

  async readLogs(
    after: number,
    raw = true,
    limit = 400,
    tail?: number,
    session?: string
  ): Promise<LogPage> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke<LogPage>("read_logs", {
        after,
        raw,
        limit,
        tail: tail ?? null,
        session: session ?? null,
      });
    }
    const tailQs = tail !== undefined ? `&tail=${tail}` : "";
    const sessionQs = session ? `&session=${encodeURIComponent(session)}` : "";
    return httpJson<LogPage>(
      `/api/logs?after=${after}&limit=${limit}${tailQs}${sessionQs}${raw ? "&raw=1" : ""}`,
      undefined,
      4000
    );
  },

  async setFraming(
    rttFraming?: "line" | "raw",
    uartFraming?: "line" | "raw"
  ): Promise<{ ok: boolean; rtt_framing: string; uart_framing: string }> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("set_framing", {
        rttFraming: rttFraming ?? null,
        uartFraming: uartFraming ?? null,
      });
    }
    return httpJson("/api/framing", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        rtt_framing: rttFraming ?? null,
        uart_framing: uartFraming ?? null,
      }),
    });
  },

  async listSessions(): Promise<{ dir: string; sessions: SessionFileSummary[] }> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("list_sessions");
    }
    return httpJson("/api/sessions");
  },

  async readSessionFile(
    file: string,
    offset = 0,
    limit = 400,
    source?: string,
    contains?: string
  ): Promise<SessionReadPage> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("read_session_file", {
        file,
        offset,
        limit,
        source: source || null,
        contains: contains || null,
      });
    }
    const qs = new URLSearchParams({
      file,
      offset: String(offset),
      limit: String(limit),
    });
    if (source && source !== "ALL") qs.set("source", source);
    if (contains) qs.set("contains", contains);
    return httpJson(`/api/sessions/read?${qs.toString()}`);
  },

  async manageDevices(params: DeviceAction): Promise<{ ok: boolean; active_device: string | null }> {
    if (isDesktop()) return window.__TAURI__!.core.invoke("manage_devices", { params });
    return httpJson("/api/devices", { method: "POST", body: JSON.stringify(params) });
  },

  async connect(
    params: Record<string, unknown>
  ): Promise<DaemonStatus & { partial_warning?: string }> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke<DaemonStatus & { partial_warning?: string }>(
        "connect_capture",
        { params }
      );
    }
    return httpJson<DaemonStatus & { partial_warning?: string }>(
      "/api/connect",
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(params),
      },
      15000
    );
  },

  async connectJlink(params: Record<string, unknown>): Promise<DaemonStatus> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke<DaemonStatus>("connect_jlink", { params });
    }
    return httpJson<DaemonStatus>(
      "/api/jlink/connect",
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(params),
      },
      15000
    );
  },

  async disconnectJlink(): Promise<DaemonStatus> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke<DaemonStatus>("disconnect_jlink");
    }
    return httpJson<DaemonStatus>("/api/jlink/disconnect", { method: "POST", body: "{}" });
  },

  async connectUart(params: Record<string, unknown>): Promise<DaemonStatus> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke<DaemonStatus>("connect_uart", { params });
    }
    return httpJson<DaemonStatus>(
      "/api/uart/connect",
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(params),
      },
      8000
    );
  },

  async disconnectUart(): Promise<DaemonStatus> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke<DaemonStatus>("disconnect_uart");
    }
    return httpJson<DaemonStatus>("/api/uart/disconnect", { method: "POST", body: "{}" });
  },

  async disconnect(): Promise<DaemonStatus> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke<DaemonStatus>("disconnect_capture");
    }
    return httpJson<DaemonStatus>("/api/disconnect", { method: "POST", body: "{}" });
  },

  async setUartLines(dtr?: boolean, rts?: boolean): Promise<{ ok: boolean }> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("set_uart_lines", { dtr, rts });
    }
    return httpJson("/api/uart/lines", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ dtr, rts }),
    });
  },

  async sendInput(params: {
    target: "rtt" | "uart";
    channel?: number;
    text?: string;
    hex?: string;
    line_ending?: string;
  }): Promise<{ ok: boolean; bytes_sent: number }> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("send_input", { params });
    }
    return httpJson("/api/send", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(params),
    });
  },

  async saveConfig(config: AppConfig): Promise<{ ok: boolean; path: string; config: AppConfig }> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("save_settings", { config });
    }
    return httpJson("/api/config", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(config),
    });
  },

  async inspectProject(
    path: string,
    toolchain?: string
  ): Promise<
    | { kind: "keil"; project: KeilProjectInfo; unified?: UnifiedProjectInfo }
    | { kind: "elf"; elf: unknown }
    | { kind: string; unified: UnifiedProjectInfo }
  > {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("inspect_project", {
        path,
        toolchain: toolchain || null,
      });
    }
    return httpJson("/api/project/inspect", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ path, toolchain: toolchain || null }),
    });
  },

  async buildFirmware(params: {
    project_path?: string;
    toolchain?: string;
    target_name?: string;
    uv4_path?: string;
    custom_build_cmd?: string;
    rebuild?: boolean;
    device_name?: string;
    timeout_secs?: number;
  }): Promise<BuildResult> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("build_firmware", { params });
    }
    const secs = params.timeout_secs ?? 1800;
    return httpJson(
      "/api/build",
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(params),
      },
      (secs + 20) * 1000
    );
  },

  async flashAndRun(params: Record<string, unknown>): Promise<FlashResult> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("flash_and_run", { params });
    }
    return httpJson(
      "/api/flash",
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(params),
      },
      660000
    );
  },

  async targetControl(
    action: "reset" | "reset_halt" | "halt" | "go" | "uart_rts_reset",
    resetMode?: "normal" | "core" | "pin"
  ): Promise<unknown> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("target_control", {
        action,
        resetMode: resetMode ?? null,
        deviceName: requestDevice,
      });
    }
    if (action === "reset") {
      return httpJson("/api/target/reset", {
        method: "POST",
        body: JSON.stringify({ mode: "normal", reset_mode: resetMode, device_name: requestDevice }),
      });
    }
    if (action === "reset_halt") {
      return httpJson("/api/target/reset", {
        method: "POST",
        body: JSON.stringify({ mode: "halt", reset_mode: resetMode, device_name: requestDevice }),
      });
    }
    if (action === "uart_rts_reset") {
      return httpJson("/api/target/reset", {
        method: "POST",
        body: JSON.stringify({ mode: "uart_rts", ms: 100, device_name: requestDevice }),
      });
    }
    return httpJson(`/api/target/${action}`, {
      method: "POST",
      body: JSON.stringify({ device_name: requestDevice }),
    });
  },

  async diagnoseTarget(elfPath?: string): Promise<TargetDiagnosis> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("diagnose_target", {
        elfPath: elfPath || null,
        deviceName: requestDevice,
      });
    }
    return httpJson("/api/target/diagnose", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ elf_path: elfPath || null, device_name: requestDevice }),
    });
  },

  async markSession(tag?: string, newSession = false): Promise<unknown> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("mark_session", {
        tag: tag || null,
        newSession,
      });
    }
    return httpJson("/api/session/mark", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ tag: tag || null, new_session: newSession }),
    });
  },

  async pickPath(
    kind: "uvprojx" | "project" | "project_dir" | "firmware" | "uv4" | "jlink_dir" | "svd"
  ): Promise<string | null> {
    if (!isDesktop()) return null;
    return window.__TAURI__!.core.invoke<string | null>("pick_path", { kind });
  },

  async listPeripherals(
    svdPath?: string,
    filter?: string
  ): Promise<{ svd_path: string; device: string; peripherals: SvdPeripheralSummary[] }> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("list_peripherals", {
        svdPath: svdPath || null,
        filter: filter || null,
        deviceName: requestDevice,
      });
    }
    return httpJson(
      "/api/svd/peripherals",
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          svd_path: svdPath || null,
          filter: filter || null,
          device_name: requestDevice,
        }),
      },
      15000
    );
  },

  async readPeripheral(
    peripheral: string,
    register?: string,
    svdPath?: string
  ): Promise<{
    svd_path: string;
    peripheral: string;
    base_address: string;
    truncated?: boolean;
    registers: DecodedRegisterValue[];
    skipped?: SkippedRegister[];
  }> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("read_peripheral", {
        peripheral,
        register: register || null,
        svdPath: svdPath || null,
        deviceName: requestDevice,
      });
    }
    return httpJson(
      "/api/svd/read",
      {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          peripheral,
          register: register || null,
          svd_path: svdPath || null,
          device_name: requestDevice,
        }),
      },
      15000
    );
  },

  async swoControl(
    action: "start" | "stop",
    cpuFreqHz = 0,
    swoFreqHz = 0,
    portMask = 1
  ): Promise<{ ok: boolean; swo_active: boolean }> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("swo_control", {
        action,
        cpuFreqHz,
        swoFreqHz,
        portMask,
        deviceName: requestDevice,
      });
    }
    return httpJson("/api/swo", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({
        action,
        cpu_freq_hz: cpuFreqHz,
        swo_freq_hz: swoFreqHz,
        port_mask: portMask,
        device_name: requestDevice,
      }),
    });
  },

  // 在线更新只在桌面端提供；浏览器页面由采集服务托管，随软件一起更新。
  checkUpdate: () => window.__TAURI__!.core.invoke<UpdateInfo>("update_check"),
  updateProgress: () => window.__TAURI__!.core.invoke<number>("update_progress"),
  installUpdate: () => window.__TAURI__!.core.invoke<void>("update_install"),

  async targetPower(action: "on" | "off" | "cycle"): Promise<unknown> {
    if (isDesktop()) {
      return window.__TAURI__!.core.invoke("target_power", { action, deviceName: requestDevice });
    }
    return httpJson("/api/target/power", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ action, device_name: requestDevice }),
    });
  },
};
