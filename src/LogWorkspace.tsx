import type { ReactNode } from "react";
import { LogStreamPane } from "./LogPane";
import type { TimeMode, ViewMode } from "./logUtils";
import { mcpCommandPath } from "./projectConfig";
import { Check, CopyButton, Field, Icon, TabList } from "./ui";
import { WaveformDock } from "./WaveformDock";
import type { Workbench } from "./workbench";
import { baseName, mcpSnippets } from "./workbenchRules";

const VIEWS: readonly (readonly [ViewMode, string])[] = [
  ["split", "分屏"],
  ["unified", "合并"],
  ["rtt", "RTT"],
  ["uart", "串口"],
];

export function LogWorkspace({ w }: { w: Workbench }) {
  const st = w.daemonStatus;
  const linked = Boolean(st?.jlink.connected || st?.jlink.rtt_active || st?.telnet?.active || st?.uart.active);
  const guide = w.mode === "live" && !linked && !w.rows.some((r) => r.source !== "SYS");
  if (guide) {
    return (
      <main className="workspace">
        <StartGuide w={w} />
      </main>
    );
  }
  const common = {
    timeMode: w.timeMode,
    ansiEnabled: w.ansiEnabled,
    newestFirst: w.newestFirst,
    autoScroll: w.autoScroll,
    autoScrollPulse: w.autoScrollPulse,
    onResumeAutoScroll: w.resumeAutoScroll,
    wrapLines: w.lineWrap,
    activeFindRowId: w.activeFindRowId,
    findMatchSet: w.findMatchSet,
  };
  const filtered = Boolean(w.query || w.exclude || w.displayCustomCount);
  const empty = (live: string, idle: string, on: boolean) =>
    filtered ? "没有符合筛选条件的日志" : on ? live : idle;
  const rttOn = Boolean(st?.jlink.rtt_active || st?.telnet?.active);
  const probeEmpty = empty(
    "已连接，等待固件输出",
    w.isEspChip ? "乐鑫芯片的日志在串口里看，调试器只用来下断点和读变量" : "连接调试器后，这里显示 RTT 日志",
    rttOn || w.mode === "demo"
  );
  const uartEmpty = empty("串口已打开，等待输出", "选择串口并打开后，这里显示串口日志", Boolean(st?.uart.active) || w.mode === "demo");
  const blocking = st?.jlink.up_channels.some((c) => c.mode === "BLOCK_IF_FIFO_FULL");
  return (
    <main className="workspace">
      <LogToolbar w={w} />
      {w.plotOpen && (
        <WaveformDock
          samples={w.telemetrySamples}
          totalCount={w.telemetryTotalCount}
          onClear={w.clearTelemetry}
          onClose={() => w.setPlotOpen(false)}
        />
      )}
      {(w.filterError || w.findResult.error) && (
        <div className="inline-err-bar" role="alert">{w.filterError || `查找的正则写法有误：${w.findResult.error}`}</div>
      )}
      <div className={`stream-grid ${w.viewMode === "split" ? "split" : ""}`}>
        {w.viewMode === "split" ? (
          <>
            <LogStreamPane
              {...common}
              title="RTT"
              header={<ProbeLink w={w} />}
              singleSource
              paneDevice={st?.probe_device}
              rows={w.rttSplit.rows}
              emptyHint={probeEmpty}
              headerExtra={blocking ? <span className="hint warn" title="缓冲区满时会卡住程序，建议固件改用不阻塞模式">阻塞模式</span> : null}
            />
            <LogStreamPane
              {...common}
              title="串口"
              header={<UartLink w={w} />}
              singleSource
              paneDevice={st?.uart_device}
              rows={w.uartSplit.rows}
              emptyHint={uartEmpty}
            />
          </>
        ) : (
          <LogStreamPane
            {...common}
            key={w.viewMode}
            title={w.viewMode === "rtt" ? "RTT" : w.viewMode === "uart" ? "串口" : "合并日志"}
            header={
              w.viewMode === "rtt" ? <ProbeLink w={w} />
                : w.viewMode === "uart" ? <><UartLink w={w} />{w.isEspChip && <ProbeLink w={w} />}</>
                : <><ProbeLink w={w} /><UartLink w={w} /></>
            }
            singleSource={w.viewMode !== "unified"}
            paneDevice={w.viewMode === "rtt" ? st?.probe_device : w.viewMode === "uart" ? st?.uart_device : undefined}
            rows={w.unifiedFiltered.rows}
            emptyHint={w.viewMode === "rtt" ? probeEmpty : w.viewMode === "uart" ? uartEmpty : empty("等待输出", "连接调试器或打开串口后显示日志", linked || w.mode === "demo")}
          />
        )}
      </div>
      <SendBar w={w} />
    </main>
  );
}

/** 多颗芯片时，链路正被另一颗占用，就提供改接到当前这颗。 */
function moveTo(w: Workbench, holder: string | null | undefined): string | null {
  return w.multiDevice && w.activeDevice && holder && holder !== w.activeDevice ? w.activeDevice : null;
}

function LinkButtons({ on, move, busy, connecting, connect, disconnect, open, close }: {
  on: boolean;
  move: string | null;
  busy: boolean;
  connecting: boolean;
  connect: () => void;
  disconnect: () => void;
  open: string;
  close: string;
}) {
  return (
    <>
      {(!on || move) && (
        <button type="button" className="btn" disabled={busy} onClick={connect}>
          {connecting ? "请稍候…" : move ? `改接「${move}」` : open}
        </button>
      )}
      {on && (
        <button type="button" className="btn quiet" disabled={busy} onClick={disconnect}>{close}</button>
      )}
    </>
  );
}

function ProbeLink({ w }: { w: Workbench }) {
  const j = w.daemonStatus?.jlink;
  const on = Boolean(j?.connected || j?.rtt_active);
  const holder = w.daemonStatus?.probe_device;
  return (
    <span className="link" title={j?.last_error ?? undefined}>
      <span className={`dot ${w.jlinkDot}`} />
      <strong>{w.isEspChip && !on ? "调试器" : j?.rtt_active ? "RTT" : "调试器"}</strong>
      {on && <span className="link-name">{holder ?? j?.device}</span>}
      {on && !j?.rtt_active && w.jlinkDot === "warn" && <span className="hint warn">没有找到 RTT</span>}
      {w.mode === "live" && (
        <LinkButtons
          on={on}
          move={on ? moveTo(w, holder) : null}
          busy={Boolean(w.busy)}
          connecting={w.busy === "connectJlink"}
          connect={() => void w.handleConnectJlink()}
          disconnect={() => void w.handleDisconnectJlink()}
          open="连接"
          close="断开"
        />
      )}
    </span>
  );
}

function UartLink({ w }: { w: Workbench }) {
  const u = w.daemonStatus?.uart;
  const on = Boolean(u?.active);
  const holder = w.daemonStatus?.uart_device;
  const ports = w.daemonStatus?.environment.serial_ports ?? [];
  const saved = w.cfg.uart_port;
  const missing = saved && !ports.some((p) => p.port.toUpperCase() === saved.toUpperCase());
  return (
    <span className="link" title={u?.last_error ?? undefined}>
      <span className={`dot ${w.uartDot}`} />
      <strong>串口</strong>
      {on ? (
        <span className="link-name">{[holder, u?.port, u?.baud].filter(Boolean).join(" · ")}</span>
      ) : w.mode === "live" ? (
        <select
          aria-label="选择串口"
          value={saved ?? ""}
          disabled={Boolean(w.busy)}
          onChange={(e) => w.patchCfg({ uart_port: e.target.value || null })}
        >
          {!saved && <option value="">{ports.length ? "选择串口" : "没有串口"}</option>}
          {missing && <option value={saved}>{saved}（未插入）</option>}
          {ports.map((p) => (
            <option key={p.port} value={p.port}>{p.port}{p.description ? ` · ${p.description}` : ""}</option>
          ))}
        </select>
      ) : null}
      {on && !u?.connected && <span className="hint warn">等待设备插回</span>}
      {w.mode === "live" && (
        <LinkButtons
          on={on}
          move={on ? moveTo(w, holder) : null}
          busy={Boolean(w.busy)}
          connecting={w.busy === "connectUart"}
          connect={() => void w.handleConnectUart()}
          disconnect={() => void w.handleDisconnectUart()}
          open="打开"
          close="关闭"
        />
      )}
    </span>
  );
}

function LogToolbar({ w }: { w: Workbench }) {
  const n = w.findResult.indices.length;
  const moreCount = w.displayCustomCount - (w.severity !== "ALL" ? 1 : 0) + (w.exclude ? 1 : 0) + (w.useRegex ? 1 : 0);
  return (
    <div className="toolbar" role="toolbar" aria-label="日志工具栏">
      <div className="row">
        <TabList label="日志显示方式" tabs={VIEWS} value={w.viewMode} onChange={w.setViewMode} />
        <input
          className="text-input filter"
          aria-label="只显示包含这些内容的日志"
          placeholder="筛选日志"
          value={w.query}
          onChange={(e) => w.setQuery(e.target.value)}
        />
        <select
          className="select-input auto"
          aria-label="日志级别"
          value={w.severity}
          onChange={(e) => w.setSeverity(e.target.value as Workbench["severity"])}
        >
          <option value="ALL">全部级别</option>
          <option value="WARN+">警告和错误</option>
          <option value="ERROR">只看错误</option>
        </select>
        {w.logDevices.length > 1 && (
          <select
            className="select-input auto"
            aria-label="只看哪颗芯片"
            value={w.deviceFilter}
            onChange={(e) => w.setDeviceFilter(e.target.value)}
          >
            <option value="ALL">全部芯片</option>
            {w.logDevices.map((d) => <option key={d} value={d}>{d}</option>)}
          </select>
        )}
        <div className="find" role="group" aria-label="查找">
          <input
            ref={w.findInputRef}
            aria-label="在日志中查找"
            placeholder="查找 Ctrl+F"
            value={w.findText}
            onChange={(e) => {
              w.setFindText(e.target.value);
              w.setFindCursor(0);
            }}
            onKeyDown={(e) => {
              if (e.key !== "Enter") return;
              e.preventDefault();
              if (e.nativeEvent.isComposing || e.keyCode === 229) return;
              w.stepFind(e.shiftKey ? -1 : 1);
            }}
          />
          {w.findText.trim() && (
            <>
              <span className="hint" aria-live="polite">{n ? `${(((w.findCursor % n) + n) % n) + 1}/${n}` : "无"}</span>
              <button type="button" aria-label="上一处" disabled={!n} onClick={() => w.stepFind(-1)}>↑</button>
              <button type="button" aria-label="下一处" disabled={!n} onClick={() => w.stepFind(1)}>↓</button>
            </>
          )}
        </div>
      </div>

      <div className="row">
        {w.mode === "live" && (w.rows[0]?.id ?? 1) > 1 && (
          <button type="button" className="btn quiet" disabled={Boolean(w.busy)} onClick={() => void w.handleLoadEarlierDisk()}>
            更早的日志
          </button>
        )}
        <button
          type="button"
          className="btn quiet"
          aria-pressed={w.autoScroll && !w.historyRows}
          title={w.historyRows ? "正在看更早的日志，点击回到实时" : "有新日志时自动滚动到最新"}
          onClick={() => (w.autoScroll && !w.historyRows ? w.setAutoScroll(false) : w.resumeAutoScroll())}
        >
          {w.historyRows ? "回到实时" : "自动滚动"}
        </button>
        <button
          type="button"
          className="btn quiet"
          aria-pressed={w.plotOpen}
          title="把日志里的数值画成曲线，如 temp=36.5"
          onClick={() => w.setPlotOpen((v) => !v)}
        >
          波形
        </button>
        <button type="button" className="btn quiet" popoverTarget="log-options" aria-pressed={moreCount > 0}>
          显示选项{moreCount > 0 ? ` ${moreCount}` : ""}
          <Icon name="more" size={12} />
        </button>
        <LogOptions w={w} />
        <button type="button" className="btn quiet" title="只清空屏幕，录制文件保留" onClick={w.clearLogs}>清屏</button>
      </div>
    </div>
  );
}

function LogOptions({ w }: { w: Workbench }) {
  return (
    <div id="log-options" popover="auto" className="popover">
      <Field id="opt-exclude" label="不显示包含这些内容的日志">
        <input id="opt-exclude" className="text-input" value={w.exclude} onChange={(e) => w.setExclude(e.target.value)} />
      </Field>
      <Check id="opt-regex" label="筛选和查找使用正则" checked={w.useRegex} onChange={w.setUseRegex} />
      <div className="grid-2">
        <Field id="opt-epoch" label="轮次">
          <select id="opt-epoch" className="select-input" value={w.epochFilter} onChange={(e) => w.setEpochFilter(e.target.value)}>
            <option value="ALL">全部</option>
            {w.epochs.map((ep) => <option key={ep} value={String(ep)}>第 {ep} 轮</option>)}
          </select>
        </Field>
        <Field id="opt-channel" label="RTT 通道">
          <select id="opt-channel" className="select-input" value={w.channelFilter} onChange={(e) => w.setChannelFilter(e.target.value)}>
            <option value="ALL">全部</option>
            {w.channels.map(([ch, name]) => <option key={ch} value={String(ch)}>{ch} {name}</option>)}
          </select>
        </Field>
        <Field id="opt-time" label="时间">
          <select id="opt-time" className="select-input" value={w.timeMode} onChange={(e) => w.setTimeMode(e.target.value as TimeMode)}>
            <option value="abs">时刻</option>
            <option value="delta">距上一条</option>
            <option value="both">两者都显示</option>
          </select>
        </Field>
        <Field id="opt-order" label="顺序">
          <select
            id="opt-order"
            className="select-input"
            value={w.newestFirst ? "new" : "old"}
            onChange={(e) => w.setNewestFirst(e.target.value === "new")}
          >
            <option value="old">最新的在下面</option>
            <option value="new">最新的在上面</option>
          </select>
        </Field>
      </div>
      <Check id="opt-wrap" label="长日志自动换行" checked={w.lineWrap} onChange={w.setLineWrap} />
      <Check id="opt-ansi" label="显示日志自带的颜色" checked={w.ansiEnabled} onChange={w.setAnsiEnabled} />
      <Check id="opt-empty" label="隐藏空行" checked={w.hideEmpty} onChange={w.setHideEmpty} />
      <Check
        id="opt-rtt-hex"
        label="RTT 按十六进制显示"
        checked={w.cfg.rtt_framing === "raw"}
        disabled={Boolean(w.busy)}
        onChange={() => void w.handleToggleFraming("rtt")}
      />
      <Check
        id="opt-uart-hex"
        label="串口按十六进制显示"
        hint="只影响之后收到的数据"
        checked={w.cfg.uart_framing === "raw"}
        disabled={Boolean(w.busy)}
        onChange={() => void w.handleToggleFraming("uart")}
      />
    </div>
  );
}

function SendBar({ w }: { w: Workbench }) {
  const st = w.daemonStatus;
  const down = st?.jlink.down_channels ?? [];
  const ready = w.mode === "demo" || (w.txTarget === "uart"
    ? Boolean(st?.uart.active)
    : Boolean(st?.jlink.rtt_active || st?.telnet?.active));
  return (
    <div className="send">
      <div className="macro-strip" role="group" aria-label="快捷指令">
        {w.macros.map((m) => (
          <span key={m.id} className="macro-chip">
            <button
              type="button"
              title={`点击发送到${m.target === "uart" ? "串口" : "RTT"}：${m.payload}\n按住 Shift 点击只填入输入框`}
              onClick={(e) => {
                if (e.shiftKey) {
                  w.setTxTarget(m.target);
                  w.setTxMode(m.mode);
                  w.setTxEnding(m.ending);
                  w.setTxText(m.payload);
                } else {
                  void w.handleSendPayload(m.target, m.mode, m.ending, m.payload, false);
                }
              }}
            >
              {m.label}
            </button>
            {!m.builtin && (
              <button type="button" className="x" aria-label={`删除快捷指令 ${m.label}`} onClick={() => w.deleteMacro(m.id)}>×</button>
            )}
          </span>
        ))}
      </div>
      <form className="row" onSubmit={w.handleTxSubmit}>
        <select
          className="select-input auto"
          aria-label="发送到"
          value={w.txTarget}
          onChange={(e) => w.setTxTarget(e.target.value as "rtt" | "uart")}
        >
          <option value="uart">发到串口</option>
          <option value="rtt">发到 RTT</option>
        </select>
        {w.txTarget === "rtt" && down.length > 1 && (
          <select className="select-input auto" aria-label="RTT 通道" value={w.txChannel} onChange={(e) => w.setTxChannel(Number(e.target.value))}>
            {down.map((c) => <option key={c.index} value={c.index}>{c.index} {c.name}</option>)}
          </select>
        )}
        <input
          className="text-input mono send-text"
          aria-label="要发送的内容"
          placeholder={
            !ready ? (w.txTarget === "uart" ? "先打开串口再发送" : "先连接调试器再发送")
              : w.txMode === "hex" ? "十六进制，如 AA 55 01" : "输入内容，回车发送"
          }
          value={w.txText}
          onChange={(e) => w.setTxText(e.target.value)}
          onKeyDown={w.handleTxKeyDown}
        />
        <select className="select-input auto" aria-label="内容格式" value={w.txMode} onChange={(e) => w.setTxMode(e.target.value as "utf8" | "hex")}>
          <option value="utf8">文本</option>
          <option value="hex">HEX</option>
        </select>
        {w.txMode === "utf8" && (
          <select
            className="select-input auto"
            aria-label="结尾换行"
            value={w.txEnding}
            onChange={(e) => w.setTxEnding(e.target.value as Workbench["txEnding"])}
          >
            <option value="crlf">加 \r\n</option>
            <option value="lf">加 \n</option>
            <option value="cr">加 \r</option>
            <option value="none">不加换行</option>
          </select>
        )}
        <button type="submit" className="btn" disabled={!ready || !w.txText.trim()}>发送</button>
        <button
          type="button"
          className="btn quiet"
          title="把输入框里的内容存成按钮"
          disabled={!w.txText.trim()}
          onClick={() => {
            w.setMacroLabel("");
            w.setMacroOpen(true);
          }}
        >
          存为快捷指令
        </button>
      </form>
    </div>
  );
}

function Step({ n, done, title, detail, children }: { n: number; done: boolean; title: string; detail: ReactNode; children?: ReactNode }) {
  return (
    <li className={done ? "done" : ""}>
      <span className="step-mark">{done ? <Icon name="check" size={14} /> : n}</span>
      <div className="grow">
        <strong>{title}</strong>
        <div className="hint">{detail}</div>
      </div>
      {children && <div className="row">{children}</div>}
    </li>
  );
}

/** 还没连接、也没有日志时，告诉用户下一步做什么。 */
function StartGuide({ w }: { w: Workbench }) {
  const { cfg } = w;
  const hasProject = Boolean(cfg.project_path);
  const hasDevice = Boolean(cfg.device);
  const off = Boolean(w.busy);
  return (
    <div className="guide">
      <div className="guide-body">
        <h1>{w.activeDevice ? `开始调试「${w.activeDevice}」` : "开始调试"}</h1>
        <ol>
          <Step n={1}
            done={hasProject}
            title="选择工程"
            detail={hasProject ? <span title={cfg.project_path ?? ""}>{baseName(cfg.project_path)}</span> : "支持 Keil、ESP-IDF、CMake、IAR 等。只看日志可以跳过"}
          >
            <button type="button" className={hasProject ? "btn quiet" : "btn primary"} onClick={() => w.setPanel("project")}>
              {hasProject ? "更换" : "选择工程"}
            </button>
          </Step>
          <Step n={2} done={hasDevice} title="确认芯片型号" detail={cfg.device ?? "选择工程后会自动填写，也可以手动填"}>
            <button type="button" className="btn quiet" onClick={() => w.setPanel("device")}>{hasDevice ? "更换" : "填写"}</button>
          </Step>
          <Step n={3}
            done={false}
            title={w.isEspChip ? "打开串口" : "连接设备"}
            detail={
              w.isEspChip
                ? `日志和烧录都走串口${cfg.uart_port ? `，将使用 ${cfg.uart_port}` : ""}`
                : `接好调试器或串口${cfg.uart_port ? `，将使用 ${cfg.uart_port}` : ""}`
            }
          >
            <button type="button" className="btn quiet" onClick={() => w.setPanel("device")}>连接设置</button>
            <button type="button" className={hasDevice ? "btn primary" : "btn"} disabled={off} onClick={() => void w.handleConnect()}>
              {w.busy === "connect" ? "连接中…" : w.isEspChip ? "打开" : "连接"}
            </button>
          </Step>
          <Step n={4} done={false} title="编译并烧录" detail="用右上角的按钮，完成后日志会显示在这里" />
        </ol>
        <div className="row guide-links">
          <button type="button" className="btn quiet" onClick={() => w.setPanel("device")}>
            {w.multiDevice ? "管理多颗芯片" : "板子上还有别的芯片？"}
          </button>
          <CopyButton
            className="btn quiet"
            label="复制 Claude Code 接入命令"
            ariaLabel="复制 Claude Code 接入命令"
            getText={() => mcpSnippets(mcpCommandPath(w.daemonStatus?.exe_path)).claude}
          />
          <button type="button" className="btn quiet" onClick={() => w.setMode("demo")}>看演示数据</button>
        </div>
      </div>
    </div>
  );
}
