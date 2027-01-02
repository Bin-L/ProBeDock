import { useCallback, useEffect, useRef, useState } from "react";
import { api, isDesktop } from "./api";
import type { UpdateInfo } from "./types";
import { Section } from "./ui";
import { formatPackageSize, updatePercent } from "./update";

const errorText = (e: unknown) => (e instanceof Error ? e.message : String(e));
const RECHECK_MS = 6 * 60 * 60 * 1000;

/** 更新状态。启动后检查一次，之后每 6 小时检查一次；结果一直显示在状态栏。 */
export function useUpdate() {
  const [info, setInfo] = useState<UpdateInfo | null>(null);
  const [checking, setChecking] = useState(false);
  const [checkError, setCheckError] = useState<string | null>(null);
  const [checkedAt, setCheckedAt] = useState<number | null>(null);
  const [percent, setPercent] = useState<number | null>(null);
  const [installError, setInstallError] = useState<string | null>(null);
  const installing = useRef(false);

  const check = useCallback(async () => {
    // 下载过程中不换掉正在安装的版本信息。
    if (installing.current) return;
    setChecking(true);
    try {
      setInfo(await api.checkUpdate());
      setCheckError(null);
      setCheckedAt(Date.now());
    } catch (e) {
      setCheckError(errorText(e));
    } finally {
      setChecking(false);
    }
  }, []);

  useEffect(() => {
    if (!isDesktop()) return;
    void check();
    const timer = window.setInterval(() => void check(), RECHECK_MS);
    return () => window.clearInterval(timer);
  }, [check]);

  const install = useCallback(async () => {
    if (installing.current) return;
    installing.current = true;
    const size = info?.release?.size ?? 0;
    setInstallError(null);
    setPercent(0);
    const timer = window.setInterval(() => {
      void api.updateProgress().then((done) => setPercent(updatePercent(done, size)), () => {});
    }, 300);
    try {
      // 成功时软件会退出并由安装程序重新打开。
      await api.installUpdate();
    } catch (e) {
      setPercent(null);
      setInstallError(errorText(e));
    } finally {
      installing.current = false;
      window.clearInterval(timer);
    }
  }, [info]);

  return { info, checking, checkError, checkedAt, percent, installError, check, install };
}

export type UpdateState = ReturnType<typeof useUpdate>;

/** 设置页的「关于与更新」。 */
export function UpdateSection({ update, disabled }: { update: UpdateState; disabled: boolean }) {
  const { info, checking, checkError, checkedAt, percent, installError } = update;
  const release = info?.release;
  const installing = percent !== null;
  return (
    <Section
      title="软件更新"
      id="update"
      actions={
        <button type="button" className="btn" disabled={checking || installing} onClick={() => void update.check()}>
          {checking ? "正在检查…" : "检查更新"}
        </button>
      }
    >
      <div className={`update-state ${release ? "has-update" : ""}`} role="status">
        <strong>
          {release
            ? `有新版本 ${release.version}`
            : checkError
              ? "没能检查更新"
              : info
                ? "已是最新版本"
                : checking
                  ? "正在检查更新…"
                  : "还没有检查过更新"}
        </strong>
        <span className="hint">
          {info && `当前版本 ${info.current}`}
          {release && `，安装包 ${formatPackageSize(release.size)}`}
          {checkedAt && `，${new Date(checkedAt).toLocaleTimeString("zh-CN", { hour: "2-digit", minute: "2-digit" })} 检查`}
        </span>
      </div>
      {checkError && <div className="notice-box err">{checkError}</div>}
      {release && (
        <>
          {release.notes && <div className="update-notes">{release.notes}</div>}
          {installing ? (
            <div role="status">
              <progress className="update-progress" max={100} value={percent} aria-label="下载进度" />
              <div className="hint">{percent < 100 ? `正在下载 ${percent}%` : "正在启动安装程序…"}</div>
            </div>
          ) : (
            <div className="row">
              <button type="button" className="btn primary" disabled={disabled || checking} onClick={() => void update.install()}>
                下载并安装
              </button>
              {disabled && <span className="hint">请等编译或烧录结束</span>}
            </div>
          )}
          <div className="hint">
            {info.installed
              ? "安装时会断开调试器和串口并关闭软件，完成后自动重新打开。"
              : "当前是免安装版，更新会打开安装向导，装好后请改用安装版。"}
          </div>
        </>
      )}
      {installError && <div className="notice-box err">{installError}</div>}
    </Section>
  );
}
