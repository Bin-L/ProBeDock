import { api } from "./api";
import { CopyButton, Section, TabList } from "./ui";
import type { DaemonStatus, ResolvedLocation, TargetDiagnosis } from "./types";
import type { DebugTab, Workbench } from "./workbench";

const TABS: readonly (readonly [DebugTab, string])[] = [
  ["diagnose", "死机现场"],
  ["svd", "外设寄存器"],
  ["bench", "通道与供电"],
];

export function DebugPane({ w }: { w: Workbench }) {
  return (
    <>
      <TabList label="调试内容" tabs={TABS} value={w.debugTab} onChange={w.setDebugTab} />
      {w.coreDebugHint && w.debugTab !== "bench" && <div className="notice-box warn">{w.coreDebugHint}</div>}
      {w.debugTab === "diagnose" && <Diagnosis w={w} />}
      {w.debugTab === "svd" && <Peripherals w={w} />}
      {w.debugTab === "bench" && <Bench w={w} />}
    </>
  );
}

function KeyValues({ values }: { values: Record<string, string> }) {
  return (
    <dl className="kv-grid">
      {Object.entries(values).map(([k, v]) => (
        <div key={k}>
          <dt>{k}</dt>
          <dd>{v}</dd>
        </div>
      ))}
    </dl>
  );
}

function Location({ label, loc }: { label: string; loc: ResolvedLocation | null | undefined }) {
  return (
    <div className="loc">
      <span className="hint">{label}</span>
      <span className="mono">{formatLoc(loc)}</span>
    </div>
  );
}

function Diagnosis({ w }: { w: Workbench }) {
  const d = w.diagnosis;
  return (
    <>
      <div className="row">
        <button type="button" className="btn" disabled={Boolean(w.busy) || w.coreDebugOff} onClick={() => void w.handleDiagnose()}>
          {w.busy === "diagnose" ? "读取中…" : d ? "重新读取" : "读取现场"}
        </button>
        {d && (
          <CopyButton
            label="复制给 AI"
            ariaLabel="复制死机现场，粘贴给 AI 分析"
            getText={() => buildAiCrashMarkdown(d, w.daemonStatus)}
          />
        )}
      </div>
      {!d ? (
        <div className="hint">程序卡死或崩溃时读取：显示停在哪个文件的哪一行、调用栈、寄存器和出错原因。</div>
      ) : (
        <>
          <Section title="停在哪里">
            <div className={`result ${d.active_exception ? "err" : "ok"}`}>
              <strong>{d.active_exception ?? "没有异常"}</strong>
              <span>
                {d.halted ? "芯片已暂停" : "芯片运行中"}
                {d.kept_halted_on_fault ? "，停在出错处" : ""} · {d.arch_family}
              </span>
            </div>
            <Location label="当前位置" loc={d.exception_pc_location ?? d.pc_location} />
            <Location label="从哪里调用" loc={d.exception_lr_location ?? d.lr_location} />
            {d.reset_reason && <div className="hint">上次复位原因：{d.reset_reason}</div>}
          </Section>
          {d.fault_hints.length > 0 && (
            <Section title="可能的原因">
              {d.fault_hints.map((h, i) => <div key={i} className="diag warn">{h}</div>)}
            </Section>
          )}
          {d.stack_backtrace.length > 0 && (
            <Section title="调用栈">
              {d.stack_backtrace.map((f) => <Location key={f.slot} label={f.slot} loc={f.location} />)}
            </Section>
          )}
          {d.exception_frame && <Section title="异常栈帧"><KeyValues values={d.exception_frame} /></Section>}
          {Object.keys(d.fault_registers).length > 0 && (
            <Section title="故障寄存器"><KeyValues values={d.fault_registers} /></Section>
          )}
          <Section title="内核寄存器"><KeyValues values={d.registers} /></Section>
        </>
      )}
    </>
  );
}

function Peripherals({ w }: { w: Workbench }) {
  const needle = w.svdFilter.trim().toLowerCase();
  const shown = w.svdPeriphs.filter((p) => !needle || p.name.toLowerCase().includes(needle));
  // 筛选后原来选中的外设可能不在列表里，以下拉框实际显示的为准。
  const current = shown.find((p) => p.name === w.selectedPeriph)?.name ?? shown[0]?.name ?? "";
  const svd = w.cfg.svd_path ?? undefined;
  const load = () =>
    w.runAction("svdList", async () => {
      const res = await api.listPeripherals(svd, "");
      w.setSvdPeriphs(res.peripherals);
      w.setSvdLoadedFrom(`${res.device} · ${res.svd_path}`);
    });
  const read = () =>
    w.runAction("svdRead", async () => {
      if (!current) return;
      const res = await api.readPeripheral(current, undefined, svd);
      w.setSelectedPeriph(res.peripheral);
      w.setSvdRegisters(res.registers);
      w.setSvdSkipped(res.skipped ?? []);
    });
  return (
    <>
      {w.svdPeriphs.length === 0 ? (
        <>
          <div className="row">
            <button type="button" className="btn" disabled={Boolean(w.busy)} onClick={() => void load()}>
              {w.busy === "svdList" ? "载入中…" : "载入外设列表"}
            </button>
          </div>
          <div className="hint">按芯片型号查找外设描述文件，逐位查看 GPIO、USART 等寄存器的当前值。</div>
        </>
      ) : (
        <>
          <input
            className="text-input mono"
            aria-label="筛选外设"
            placeholder="筛选，如 USART1、GPIOA"
            value={w.svdFilter}
            onChange={(e) => w.setSvdFilter(e.target.value)}
          />
          <div className="input-row">
            <select
              className="select-input mono"
              aria-label="选择外设"
              value={current}
              onChange={(e) => w.setSelectedPeriph(e.target.value)}
            >
              {shown.length === 0 && <option value="">没有匹配的外设</option>}
              {shown.map((p) => (
                <option key={p.name} value={p.name}>{p.name} ({p.base_address})</option>
              ))}
            </select>
            <button type="button" className="btn" disabled={Boolean(w.busy) || !current || w.coreDebugOff} onClick={() => void read()}>
              {w.busy === "svdRead" ? "读取中…" : "读取"}
            </button>
          </div>
          <div className="row">
            <span className="hint mono grow">{w.svdLoadedFrom}</span>
            <button type="button" className="btn quiet" disabled={Boolean(w.busy)} onClick={() => void load()}>重新载入</button>
          </div>
        </>
      )}
      {w.svdRegisters.map((reg) => (
        <div key={reg.name} className="register">
          <div className="register-head mono">
            <strong>{reg.name}</strong>
            <span className="hint">{reg.offset}</span>
            <span className="register-value">{reg.raw_value}</span>
          </div>
          {reg.fields.length > 0 && (
            <KeyValues values={Object.fromEntries(reg.fields.map((f) => [`${f.name}${f.bits}`, f.hex]))} />
          )}
        </div>
      ))}
      {w.svdSkipped.length > 0 && (
        <Section title="没有读取的寄存器">
          {w.svdSkipped.map((r) => (
            <div key={r.name} className="hint"><span className="mono">{r.name}</span>：{r.reason}</div>
          ))}
        </Section>
      )}
    </>
  );
}

function Bench({ w }: { w: Workbench }) {
  const jlink = w.daemonStatus?.jlink;
  const channels = [...(jlink?.up_channels ?? []), ...(jlink?.down_channels ?? [])];
  const power = (action: "on" | "off" | "cycle") =>
    void w.runAction("power", async () => { await api.targetPower(action); });
  const off = Boolean(w.busy);
  return (
    <>
      <Section title="目标板供电">
        <div className="row">
          <button type="button" className="btn" disabled={off} onClick={() => power("cycle")}>断电重启</button>
          <button type="button" className="btn" disabled={off} onClick={() => power("on")}>通电</button>
          <button type="button" className="btn" disabled={off} onClick={() => power("off")}>断电</button>
        </div>
        <div className="hint">
          {w.cfg.power_cycle_cmd ? "使用「设备」里填写的外部电源脚本。" : "由 J-Link 的 5V 引脚供电。用 ST-Link 或独立电源时，请在「设备」里填写外部电源脚本。"}
        </div>
      </Section>
      {!w.isEspChip && (
        <>
          <Section title="SWO 输出">
            <div className="row">
              <button
                type="button"
                className="btn"
                disabled={off || (w.coreDebugOff && !jlink?.swo_active)}
                onClick={() =>
                  void w.runAction("swo", async () => {
                    await api.swoControl(jlink?.swo_active ? "stop" : "start");
                    await w.refreshStatus(false, false);
                  })
                }
              >
                {jlink?.swo_active ? "停止" : "开始采集"}
              </button>
            </div>
            <div className="hint">固件用 ITM 端口 0 打印、且接了 SWO 引脚时使用。</div>
          </Section>
          <Section title="RTT 通道">
            {channels.length === 0 && <div className="hint">连接调试器并找到 RTT 后显示。</div>}
            {channels.map((c) => (
              <div key={`${c.direction}-${c.index}`} className="loc">
                <span className="hint">{c.direction === "down" ? "发送" : "接收"} {c.index}</span>
                <span className="mono">
                  {c.name} · {c.buffer_size} B
                  {c.mode === "BLOCK_IF_FIFO_FULL" && (
                    <span className="hint warn"> 缓冲区满时会卡住程序，建议改用不阻塞模式</span>
                  )}
                </span>
              </div>
            ))}
          </Section>
        </>
      )}
    </>
  );
}

function formatLoc(loc: ResolvedLocation | null | undefined): string {
  if (!loc) return "—";
  const fn = loc.function ? `${loc.function} ` : "";
  const file = loc.file ? `${loc.file}:${loc.line ?? "?"}` : loc.address;
  return `${fn}(${file})`;
}

function buildAiCrashMarkdown(
  diag: TargetDiagnosis,
  status: DaemonStatus | null
): string {
  const lines = [
    `## ProbeDock Target Diagnosis (${diag.arch_family})`,
    `- Device: ${status?.jlink.device ?? status?.config.device ?? "unknown"}`,
    `- State: halted=${diag.halted}, active_exception=${diag.active_exception ?? "None (Thread Mode)"}`,
    `- PC: ${formatLoc(diag.pc_location)}`,
    `- LR: ${formatLoc(diag.lr_location)}`,
  ];
  if (diag.fault_hints.length) {
    lines.push("### Fault Hints");
    diag.fault_hints.forEach((h) => lines.push(`- ${h}`));
  }
  if (diag.exception_frame) {
    lines.push("### Stacked Exception Frame");
    Object.entries(diag.exception_frame).forEach(([k, v]) => lines.push(`- ${k}: ${v}`));
    if (diag.exception_pc_location) {
      lines.push(`- Faulting PC: ${formatLoc(diag.exception_pc_location)}`);
    }
    if (diag.exception_lr_location) {
      lines.push(`- Faulting LR: ${formatLoc(diag.exception_lr_location)}`);
    }
  }
  if (diag.stack_backtrace.length) {
    lines.push("### Stack Backtrace");
    diag.stack_backtrace.forEach((f) => lines.push(`- ${f.slot}: ${formatLoc(f.location)}`));
  }
  return lines.join("\n");
}
