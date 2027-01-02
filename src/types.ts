export type Source = "RTT" | "UART" | "SYS" | "SWO";
export type Direction = "tx" | "rx";

export interface Row {
  id: number;
  ts: number;
  epoch?: number;
  source: Source;
  /** 多设备时，这一行来自哪个设备。 */
  device?: string;
  direction?: Direction;
  channel?: number;
  channel_name?: string;
  text: string;
  raw?: string;
}

export interface LogPage {
  session: string;
  label: string;
  file: string;
  epoch?: number;
  first: number;
  last: number;
  from_disk?: boolean;
  rows: Row[];
}

export interface AppConfig {
  config_version?: number;
  jlink_dir: string | null;
  uv4_path: string | null;
  project_path: string | null;
  target_name: string | null;
  device: string | null;
  interface: string;
  speed_khz: number;
  probe_serial: string | null;
  rtt_mode: string;
  rtt_telnet_port: number;
  rtt_address: string | null;
  uart_port: string | null;
  uart_baud: number;
  uart_data_bits: number;
  uart_parity: string;
  uart_stop_bits: number;
  uart_dtr: boolean;
  uart_rts: boolean;
  uart_flow_control: string;
  svd_path: string | null;
  power_cycle_cmd: string | null;
  out_dir: string | null;
  custom_build_cmd: string | null;
  custom_firmware_path: string | null;
  probe_backend?: string;
  rtt_framing?: string;
  uart_framing?: string;
  boot_banner_regex?: string | null;
  no_auto_halt?: boolean;
  auto_unlock_protection?: boolean;
  auto_lock_protection?: boolean;
  recordings_max_mb?: number;
  toolchain?: string | null;
  flash_baud?: number;
  idf_path?: string | null;
  active_device?: string | null;
}

export interface DeviceSummary {
  name: string;
  active: boolean;
  device: string | null;
  project_path: string | null;
  uart_port: string | null;
  esp_idf: boolean;
  holds_probe: boolean;
  holds_uart: boolean;
}

export interface JobProgress {
  kind: "build" | "flash" | string;
  stage: string;
  percent: number | null;
  started_ms: number;
}

export interface SkippedRegister {
  name: string;
  address: string;
  reason: string;
}

export interface ProbeListEntry {
  backend: "jlink_dll" | "probe_rs" | string;
  id: string;
  serial_number: string | null;
  vendor_id: string | null;
  product_id: string | null;
  product: string;
  connection: string;
  driver_hint: string | null;
}

export interface UsbProbeDiagnostic {
  kind: string;
  vid: string;
  pid: string | null;
  name: string;
  driver_service: string | null;
  health: "ok" | "warn" | "error" | string;
  hint: string;
  hardware_id: string;
}

export interface ToolingDiscovery {
  cmake_path: string | null;
  ninja_path: string | null;
  arm_gcc_path: string | null;
  iarbuild_path: string | null;
  cargo_path: string | null;
  cbuild_path: string | null;
  probe_rs_path: string | null;
  cube_clt_dir: string | null;
}

export interface RttChannelInfo {
  index: number;
  direction: string;
  name: string;
  buffer_size: number;
  flags?: number;
  mode?: string;
}

export interface SerialPortInfo {
  port: string;
  friendly_name: string;
  description: string | null;
  hardware_id: string | null;
}

export interface EnvironmentSummary {
  jlink: {
    found: boolean;
    dir: string | null;
    dll_path: string | null;
    exe_path: string | null;
    version: string | null;
    source: string | null;
  };
  keil: {
    found: boolean;
    uv4_path: string | null;
    root_dir: string | null;
    version: string | null;
    source: string | null;
  };
  serial_ports: SerialPortInfo[];
  tooling?: ToolingDiscovery;
  usb_probes?: UsbProbeDiagnostic[];
}

export interface DaemonStatus {
  service_port: number;
  config_path: string;
  config: AppConfig;
  session: {
    session: string;
    label: string;
    file: string;
    epoch: number;
    first: number;
    last: number;
    in_memory: number;
    reset_loop_detected?: boolean;
    reset_loop_devices?: string[];
    device_reset_count?: number;
    write_error?: string | null;
  };
  demo: boolean;
  rtt_mode: string;
  active_backend?: string;
  jlink: {
    connected: boolean;
    rtt_active: boolean;
    swo_active?: boolean;
    dll_path: string | null;
    serial_number: number | null;
    device: string | null;
    interface: string;
    speed_khz: number;
    rtt_address: string | null;
    up_channels: RttChannelInfo[];
    down_channels: RttChannelInfo[];
    last_error: string | null;
  };
  uart: {
    active: boolean;
    connected: boolean;
    port: string | null;
    baud: number;
    framing: string;
    dtr?: boolean;
    rts?: boolean;
    flow_control?: string;
    raw_mode?: boolean;
    last_error: string | null;
  };
  telnet: {
    active: boolean;
    connected: boolean;
    port: number | null;
    raw_mode?: boolean;
    last_error: string | null;
  };
  probes: ProbeListEntry[];
  probes_error?: string | null;
  environment: EnvironmentSummary;
  job?: JobProgress | null;
  devices?: DeviceSummary[];
  probe_device?: string | null;
  uart_device?: string | null;
  /** 当前工程是 ESP-IDF 工程：经串口烧录，调试器按需接上。 */
  esp_idf?: boolean;
  /** 当前芯片不能自动加解读保护的原因；支持时为空。 */
  protection_unsupported?: string | null;
  exe_path?: string | null;
}

export interface GenericTargetInfo {
  name: string;
  device: string | null;
  firmware_path: string | null;
  elf_path: string | null;
  hex_path: string | null;
  map_path: string | null;
  rtt_address: string | null;
  flash_limit_bytes?: number | null;
  ram_limit_bytes?: number | null;
}

export interface UnifiedProjectInfo {
  kind: string;
  project_path: string;
  project_dir: string;
  targets: GenericTargetInfo[];
  presets: string[];
  notes: string[];
}

export interface SessionFileSummary {
  file: string;
  path: string;
  size_bytes: number;
  modified_ms: number;
  active: boolean;
}

export interface SessionReadPage {
  file: string;
  path: string;
  offset: number;
  limit: number;
  total_matched: number;
  has_more: boolean;
  next_offset?: number | null;
  rows: Row[];
}

export interface KeilTargetInfo {
  name: string;
  device: string;
  cpu_type: string | null;
  output_dir: string;
  output_name: string;
  listing_path: string;
  create_hex_file: boolean;
  axf_path: string;
  hex_path: string;
  map_path: string;
  build_log_path: string;
  axf_exists: boolean;
  hex_exists: boolean;
  rtt_address: string | null;
  flash_limit_bytes?: number | null;
  ram_limit_bytes?: number | null;
  svd_hint?: string | null;
}

export interface KeilProjectInfo {
  project_path: string;
  project_dir: string;
  targets: KeilTargetInfo[];
}

export interface BuildDiagnostic {
  file: string | null;
  line: number | null;
  severity: string;
  code: string | null;
  message: string;
}

export interface BuildResult {
  success: boolean;
  toolchain?: string;
  project_path: string;
  target_name: string;
  uv4_path: string;
  exit_code: number | null;
  timed_out: boolean;
  duration_ms: number;
  errors: number;
  warnings: number;
  diagnostics: BuildDiagnostic[];
  summary_line: string | null;
  raw_log_tail: string;
  device: string;
  axf_path: string | null;
  hex_path: string | null;
  map_path: string | null;
  firmware_path: string | null;
  artifact_note?: string | null;
  rtt_address: string | null;
  flash_limit_bytes?: number | null;
  ram_limit_bytes?: number | null;
  footprint?: MemoryFootprint | null;
}

export interface MemoryFootprint {
  flash_used_bytes: number;
  ram_used_bytes: number;
  ro_code_bytes: number;
  ro_data_bytes: number;
  rw_data_bytes: number;
  zi_data_bytes: number;
  flash_limit_bytes?: number | null;
  ram_limit_bytes?: number | null;
  flash_delta_bytes?: number | null;
  ram_delta_bytes?: number | null;
  source: string;
}

export interface SvdPeripheralSummary {
  name: string;
  base_address: string;
  group_name: string | null;
  description: string | null;
  register_count: number;
}

export interface DecodedRegisterValue {
  name: string;
  address: string;
  offset: string;
  raw_value: string;
  fields: {
    name: string;
    bits: string;
    value: number;
    hex: string;
    description: string | null;
  }[];
}

export interface ProtectionReport {
  unlocked: boolean;
  locked: boolean;
  power_cycle_required: boolean;
  note: string | null;
}

export interface FlashResult {
  tool?: string;
  app_only?: boolean;
  note?: string | null;
  protection?: ProtectionReport | null;
  firmware_path: string;
  elf_path: string | null;
  rtt_address: string | null;
  bytes_written: number;
  skipped_identical?: boolean;
  sha256?: string | null;
  rtt_attached: boolean;
  up_channels: RttChannelInfo[];
  down_channels: RttChannelInfo[];
  duration_ms: number;
}

export interface ResolvedLocation {
  address: string;
  function: string | null;
  file: string | null;
  line: number | null;
  column: number | null;
}

export interface TargetDiagnosis {
  halted: boolean;
  auto_halted_for_sample: boolean;
  kept_halted_on_fault?: boolean;
  arch_family: string;
  active_exception: string | null;
  reset_reason?: string | null;
  registers: Record<string, string>;
  fault_registers: Record<string, string>;
  fault_hints: string[];
  pc_location: ResolvedLocation | null;
  lr_location: ResolvedLocation | null;
  exception_frame: Record<string, string> | null;
  exception_pc_location: ResolvedLocation | null;
  exception_lr_location: ResolvedLocation | null;
  stack_backtrace: { slot: string; location: ResolvedLocation }[];
}

export interface UpdateInfo {
  current: string;
  /** false 为免安装版。 */
  installed: boolean;
  /** 比当前新的版本；已是最新时为 null。 */
  release: { version: string; notes: string; published_at: string; size: number } | null;
}
