import { useEffect, useState } from "react";
import { isDesktop } from "./api";
import { PathInput } from "./DevicePane";
import { Check, Field, More, Section } from "./ui";
import type { BuildResult, FlashResult, MemoryFootprint } from "./types";
import type { Workbench } from "./workbench";
import { baseName } from "./workbenchRules";

/** 工程、编译与烧录。 */
export function ProjectPane({ w }: { w: Workbench }) {
  const { cfg, patchCfg, daemonStatus: st, projectInfo, unifiedProject, toolchainOverride } = w;
  const targets = projectInfo?.targets ?? unifiedProject?.targets ?? [];
  const noProtect = st?.protection_unsupported;
  // 手输的路径先放在这里，确认后再解析，免得旧工程的目标和芯片被配到新路径上。
  const [path, setPath] = useState(cfg.project_path ?? "");
  useEffect(() => setPath(cfg.project_path ?? ""), [cfg.project_path]);

  return (
    <>
      <BuildSummary result={w.buildResult} />
      <FlashSummary result={w.flashResult} />

      <Section title="工程">
        <Field id="cfg-proj" label="工程文件或目录" hint="支持 Keil、ESP-IDF、CMake、IAR、CMSIS csolution 和 Cargo">
          <form
            className="input-row"
            onSubmit={(e) => {
              e.preventDefault();
              void w.handleInspectProject(path);
            }}
          >
            <input
              id="cfg-proj"
              className="text-input mono"
              placeholder=".uvprojx、CMakeLists.txt 或目录"
              value={path}
              onChange={(e) => setPath(e.target.value)}
            />
            <button type="submit" className="btn" disabled={Boolean(w.busy)}>
              {w.busy === "inspect" ? "读取中…" : path.trim() === (cfg.project_path ?? "") ? "重新读取" : "打开"}
            </button>
          </form>
          {isDesktop() && (
            <div className="row">
              <button type="button" className="btn" onClick={() => void w.pickAndApply("project")}>
                选择文件
              </button>
              <button type="button" className="btn" onClick={() => void w.pickAndApply("project_dir")}>
                选择目录
              </button>
            </div>
          )}
        </Field>

        {targets.length > 0 && (
          <Field id="cfg-target" label="编译目标">
            <select
              id="cfg-target"
              className="select-input"
              value={cfg.target_name ?? targets[0].name}
              onChange={(e) => {
                const chosen = targets.find((t) => t.name === e.target.value);
                patchCfg({ target_name: e.target.value, device: chosen?.device || cfg.device, rtt_address: null });
              }}
            >
              {targets.map((t) => (
                <option key={t.name} value={t.name}>
                  {t.name}
                  {t.device ? ` (${t.device})` : ""}
                </option>
              ))}
            </select>
          </Field>
        )}

        {w.isEspIdf && (
          <Field id="cfg-flash-baud" label="烧录波特率" hint="烧录失败时可以降低">
            <select
              id="cfg-flash-baud"
              className="select-input"
              value={cfg.flash_baud ?? 460800}
              onChange={(e) => patchCfg({ flash_baud: Number(e.target.value) })}
            >
              {Array.from(new Set([115200, 460800, 921600, cfg.flash_baud ?? 460800])).map((b) => (
                <option key={b} value={b}>{b}</option>
              ))}
            </select>
          </Field>
        )}

        {cfg.custom_firmware_path && cfg.project_path && toolchainOverride !== "custom" && (
          <div className="notice-box warn">
            「烧录」会使用单独指定的固件 {baseName(cfg.custom_firmware_path)}，而不是工程编译出来的。
            <button type="button" className="btn" onClick={() => patchCfg({ custom_firmware_path: null })}>
              改回工程固件
            </button>
          </div>
        )}

        <More title="工程高级设置" hint="编译工具、固件、SVD">
          <Field id="cfg-toolchain" label="编译工具">
            <select
              id="cfg-toolchain"
              className="select-input"
              value={toolchainOverride}
              onChange={(e) => patchCfg({ toolchain: e.target.value === "auto" ? null : e.target.value })}
            >
              <option value="auto">自动识别</option>
              <option value="keil">Keil MDK (.uvprojx)</option>
              <option value="keil_uvmpw">Keil 多工程 (.uvmpw)</option>
              <option value="esp_idf">ESP-IDF</option>
              <option value="cmake">CMake</option>
              <option value="cbuild">CMSIS-Toolbox (.csolution.yml)</option>
              <option value="iar">IAR EWARM</option>
              <option value="cargo">Rust (Cargo.toml)</option>
              <option value="custom">自定义命令</option>
            </select>
          </Field>
          {toolchainOverride === "custom" && (
            <Field id="cfg-custom-cmd" label="编译命令">
              <input
                id="cfg-custom-cmd"
                className="text-input mono"
                placeholder="make -j8"
                value={cfg.custom_build_cmd ?? ""}
                onChange={(e) => patchCfg({ custom_build_cmd: e.target.value || null })}
              />
            </Field>
          )}
          {!w.isEspIdf && (
            <Field id="cfg-fw" label="单独指定固件" hint="留空时烧录工程编译出来的固件">
              <PathInput
                id="cfg-fw"
                value={cfg.custom_firmware_path}
                placeholder=".hex、.axf、.elf 或 .bin"
                onChange={(v) => patchCfg({ custom_firmware_path: v })}
                onPick={() => void w.pickAndApply("firmware")}
              />
            </Field>
          )}
          <Field id="cfg-svd" label="外设描述文件 (SVD)" hint="留空时按芯片型号自动查找">
            <PathInput
              id="cfg-svd"
              value={cfg.svd_path}
              placeholder="自动"
              onChange={(v) => patchCfg({ svd_path: v })}
              onPick={() => void w.pickAndApply("svd")}
            />
          </Field>
        </More>
      </Section>

      {!w.isEspIdf && (
        <Section title="读保护">
          {noProtect && <div className="hint">{noProtect}</div>}
          <Check
            id="cfg-auto-unlock"
            label="烧录前自动解除"
            hint={<>只在芯片已加保护时执行，会<b>擦除整片 Flash</b>，包括保存的参数和校准数据。</>}
            checked={Boolean(cfg.auto_unlock_protection)}
            disabled={Boolean(noProtect) && !cfg.auto_unlock_protection}
            onChange={(v) => patchCfg({ auto_unlock_protection: v })}
          />
          <Check
            id="cfg-auto-lock"
            label="烧录后自动加锁（出厂用）"
            hint="加 Level 1 保护并断开调试器，重新上电后才运行，之后不能再调试。日常开发请关闭。"
            checked={Boolean(cfg.auto_lock_protection)}
            disabled={Boolean(noProtect) && !cfg.auto_lock_protection}
            onChange={(v) => patchCfg({ auto_lock_protection: v })}
          />
          <More title="支持哪些芯片">
            <div className="hint">
              STM32 F0/F1/F2/F3/F4/F7、G0/G4、C0、L0/L1/L4/L5、U0/U3/U5、H7、WL；GD32
              F10x/F1x0/F20x/F30x/F3x0/F403/F4xx、E10x/E23x/E50x、C10x、L233。GD32 请填 GD32 的型号。不会写入不可恢复的 Level 2。
            </div>
          </More>
        </Section>
      )}
    </>
  );
}

const kb = (n: number, digits = 1) => `${(n / 1024).toFixed(digits)} KB`;

function Usage({ name, used, limit, delta }: {
  name: string;
  used: number;
  limit?: number | null;
  delta?: number | null;
}) {
  return (
    <div className="usage">
      <div className="usage-text">
        <span>{name}</span>
        <span className="mono">
          {kb(used)}
          {limit ? ` / ${kb(limit, 0)}` : ""}
          {typeof delta === "number" && delta !== 0 && (
            <em className={delta > 0 ? "up" : "down"}>
              {delta > 0 ? "+" : ""}
              {delta} B
            </em>
          )}
        </span>
      </div>
      {limit ? <meter min={0} max={limit} high={limit * 0.9} optimum={0} value={used} aria-label={`${name} 占用`} /> : null}
    </div>
  );
}

function Footprint({ f }: { f: MemoryFootprint }) {
  return (
    <>
      <Usage name="Flash" used={f.flash_used_bytes} limit={f.flash_limit_bytes} delta={f.flash_delta_bytes} />
      <Usage name="RAM" used={f.ram_used_bytes} limit={f.ram_limit_bytes} delta={f.ram_delta_bytes} />
    </>
  );
}

function BuildSummary({ result: b }: { result: BuildResult | null }) {
  if (!b) return null;
  return (
    <Section title="最近一次编译">
      <div className={`result ${b.success ? "ok" : "err"}`}>
        <strong>{b.success ? "编译成功" : "编译失败"}</strong>
        <span>
          {b.errors} 个错误，{b.warnings} 个警告，用时 {(b.duration_ms / 1000).toFixed(1)} 秒
        </span>
      </div>
      {b.artifact_note && <div className="notice-box warn">{b.artifact_note}</div>}
      {b.footprint && <Footprint f={b.footprint} />}
      {b.diagnostics.slice(0, 30).map((d, i) => (
        <div key={i} className={`diag ${d.severity === "error" ? "err" : "warn"}`}>
          <div>{d.message}</div>
          <div className="hint mono">
            {d.file ?? "编译器"}
            {d.line ? `:${d.line}` : ""}
            {d.code ? ` [${d.code}]` : ""}
          </div>
        </div>
      ))}
      {b.raw_log_tail && (
        <More title="编译输出">
          <pre className="code">{b.raw_log_tail}</pre>
        </More>
      )}
    </Section>
  );
}

function FlashSummary({ result: f }: { result: FlashResult | null }) {
  if (!f) return null;
  const protection = [
    f.protection?.unlocked && "烧录前已解除读保护（整片擦除）",
    f.protection?.locked && "烧录后已加锁，请重新上电",
  ].filter(Boolean);
  return (
    <Section title="最近一次烧录">
      <div className="result ok">
        <strong>{f.skipped_identical ? "内容一致，没有重复擦写" : `已写入 ${kb(f.bytes_written)}`}</strong>
        <span>用时 {(f.duration_ms / 1000).toFixed(1)} 秒</span>
      </div>
      <div className="hint mono">{f.firmware_path}</div>
      {protection.length > 0 && <div className="notice-box warn">{protection.join("；")}</div>}
      {f.protection?.note && <div className="hint">{f.protection.note}</div>}
      {f.note && <div className="hint">{f.note}</div>}
    </Section>
  );
}
