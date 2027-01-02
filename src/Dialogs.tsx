import { RowTagBadges } from "./LogPane";
import { formatClock, formatRowDisplayText, levelOf, rowDirection } from "./logUtils";
import { Field, Icon } from "./ui";
import type { Workbench } from "./workbench";

/** 以前录下的日志。 */
export function ReplayDialog({ w }: { w: Workbench }) {
  const view = w.replayView;
  const turn = (offset: number, previous: number[]) =>
    view && void w.loadReplayPage(w.replayFile, offset, view.source, view.contains, previous);
  return (
    <dialog ref={w.replayDialogRef} className="replay-dialog" closedby="any" aria-labelledby="replay-title">
      <div className="dialog-body">
        <div className="section-head">
          <h1 id="replay-title">录制的日志</h1>
          <button type="button" className="btn quiet icon-btn" aria-label="关闭" onClick={() => w.setReplayOpen(false)}>
            <Icon name="close" />
          </button>
        </div>
        <form
          className="row"
          onSubmit={(e) => {
            e.preventDefault();
            void w.loadReplayPage(w.replayFile, 0, w.replaySource, w.replayContains);
          }}
        >
          <select
            className="select-input auto"
            aria-label="日志来源"
            value={w.replaySource}
            onChange={(e) => {
              w.setReplaySource(e.target.value);
              if (w.replayFile) void w.loadReplayPage(w.replayFile, 0, e.target.value, w.replayContains);
            }}
          >
            <option value="ALL">全部来源</option>
            <option value="RTT">RTT</option>
            <option value="UART">串口</option>
            <option value="SWO">SWO</option>
            <option value="SYS">操作记录</option>
          </select>
          <input
            className="text-input filter"
            aria-label="筛选录制内容"
            placeholder="筛选内容"
            value={w.replayContains}
            onChange={(e) => w.setReplayContains(e.target.value)}
          />
          <button type="submit" className="btn" disabled={!w.replayFile}>筛选</button>
          <span className="hint">{w.replayLoading ? "正在读取…" : `共 ${w.replayTotal} 条`}</span>
        </form>
        {w.replayError && <div role="alert" className="notice-box err">{w.replayError}</div>}
        <div className="replay-grid">
          <div className="replay-list" role="region" aria-label="录制列表">
            {w.replaySessions.length === 0 && <div className="pane-empty">还没有录制</div>}
            {w.replaySessions.map((s) => (
              <button
                key={s.file}
                type="button"
                title={s.file}
                aria-current={w.replayFile === s.file ? "true" : undefined}
                onClick={() => void w.loadReplayPage(s.file, 0, w.replaySource, w.replayContains)}
              >
                <span>{new Date(s.modified_ms).toLocaleString("zh-CN", { dateStyle: "short", timeStyle: "short" })}</span>
                <span className="hint">{s.active ? "正在录制 · " : ""}{(s.size_bytes / 1024).toFixed(0)} KB</span>
              </button>
            ))}
          </div>
          <div className="replay-rows" tabIndex={0} role="region" aria-label="录制内容">
            {w.replayRows.length === 0 && !w.replayLoading && (
              <div className="pane-empty">{w.replayFile ? "没有符合条件的日志" : "在左边选择一次录制"}</div>
            )}
            {w.replayRows.map((r) => {
              const sev = levelOf(r);
              const cls = ["log-row", rowDirection(r) === "tx" && "is-tx", sev === "ERROR" && "is-err", sev === "WARN" && "is-warn"];
              return (
                <div key={`${r.id}-${r.ts}`} className={cls.filter(Boolean).join(" ")}>
                  <span className="ts-col">{formatClock(r.ts)}</span>
                  <RowTagBadges row={r} />
                  <span className="msg-col">{formatRowDisplayText(r)}</span>
                </div>
              );
            })}
          </div>
        </div>
        <div className="dialog-actions">
          <button
            type="button"
            className="btn"
            disabled={w.replayLoading || !view?.previousOffsets.length}
            onClick={() => view && turn(view.previousOffsets[view.previousOffsets.length - 1], view.previousOffsets.slice(0, -1))}
          >
            上一页
          </button>
          <button
            type="button"
            className="btn"
            disabled={w.replayLoading || w.replayNextOffset === null}
            onClick={() => view && w.replayNextOffset !== null && turn(w.replayNextOffset, [...view.previousOffsets, w.replayOffset])}
          >
            下一页
          </button>
        </div>
      </div>
    </dialog>
  );
}

export function MacroDialog({ w }: { w: Workbench }) {
  return (
    <dialog ref={w.macroDialogRef} closedby="any" aria-labelledby="macro-title">
      <form className="dialog-body" onSubmit={w.handleSaveMacro}>
        <h1 id="macro-title">存为快捷指令</h1>
        <Field id="macro-name" label="按钮名称">
          <input
            id="macro-name"
            className="text-input"
            autoFocus
            placeholder="如 校准零点"
            value={w.macroLabel}
            onChange={(e) => w.setMacroLabel(e.target.value)}
          />
        </Field>
        <div className="hint">
          点击后发送到{w.txTarget === "uart" ? "串口" : "RTT"}：<span className="mono">{w.txText.trim()}</span>
        </div>
        <div className="dialog-actions">
          <button type="button" className="btn" onClick={() => w.setMacroOpen(false)}>取消</button>
          <button type="submit" className="btn primary" disabled={!w.txText.trim()}>保存</button>
        </div>
      </form>
    </dialog>
  );
}

/** 操作结果通知。鼠标停在上面时不会消失。 */
export function Toasts({ w }: { w: Workbench }) {
  const { toasts, toastHoldRef, toastTimerRef, armToastTimer } = w;
  const hold = () => {
    toastHoldRef.current = true;
    if (toastTimerRef.current !== null) {
      window.clearTimeout(toastTimerRef.current);
      toastTimerRef.current = null;
    }
  };
  const release = () => {
    toastHoldRef.current = false;
    armToastTimer();
  };
  return (
    <div ref={w.toastPopoverRef} className="toast-popover" popover="manual" role="region" aria-label="通知">
      <p className="sr-only" aria-live="polite">{toasts.at(-1)?.text ?? ""}</p>
      {toasts.length > 0 && (
        <div
          className="toast-stack"
          onPointerEnter={hold}
          onPointerLeave={release}
          onFocus={hold}
          onBlur={(e) => !e.currentTarget.contains(e.relatedTarget as Node | null) && release()}
        >
          {toasts.map((t, i) => (
            <div key={t.id} className={`toast-item ${t.kind}`}>
              <span className="grow">{t.text}{t.count > 1 ? `（${t.count} 次）` : ""}</span>
              {t.actionLabel && t.onAction && (
                <button
                  type="button"
                  className="btn"
                  onClick={() => {
                    t.onAction?.();
                    w.dismissToasts();
                  }}
                >
                  {t.actionLabel}
                </button>
              )}
              {i === 0 && (
                <button type="button" className="btn quiet icon-btn" aria-label="关闭通知" onClick={w.dismissToasts}>
                  <Icon name="close" size={14} />
                </button>
              )}
            </div>
          ))}
        </div>
      )}
    </div>
  );
}
