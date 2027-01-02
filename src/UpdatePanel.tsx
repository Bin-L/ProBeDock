import { useCallback, useEffect, useRef, useState } from "react";
import { api, isDesktop } from "./api";
import type { UpdateInfo } from "./types";
import { formatPackageSize, updatePercent } from "./update";

const errorText = (e: unknown) => (e instanceof Error ? e.message : String(e));

/** 更新状态。启动后自动检查一次，失败不打扰用户；手动检查时才显示原因。 */
export function useUpdate() {
  const [info, setInfo] = useState<UpdateInfo | null>(null);
  const [checking, setChecking] = useState(false);
  const [percent, setPercent] = useState<number | null>(null);
  const [message, setMessage] = useState<{ error: boolean; text: string } | null>(null);
  const started = useRef(false);

  const check = useCallback(async (manual: boolean) => {
    setChecking(true);
    setMessage(null);
    try {
      const next = await api.checkUpdate();
      setInfo(next);
      if (manual && !next.release) setMessage({ error: false, text: "已经是最新版本" });
    } catch (e) {
      if (manual) setMessage({ error: true, text: errorText(e) });
    } finally {
      setChecking(false);
    }
  }, []);

  useEffect(() => {
    if (!isDesktop() || started.current) return;
    started.current = true;
    void check(false);
  }, [check]);

  const install = useCallback(async () => {
    const size = info?.release?.size ?? 0;
    setMessage(null);
    setPercent(0);
    const timer = window.setInterval(() => {
      void api.updateProgress().then((done) => setPercent(updatePercent(done, size)), () => {});
    }, 300);
    try {
      // 成功时软件会退出并由安装程序重新打开。
      await api.installUpdate();
    } catch (e) {
      setPercent(null);
      setMessage({ error: true, text: errorText(e) });
    } finally {
      window.clearInterval(timer);
    }
  }, [info]);

  return { info, checking, percent, message, check, install };
}

export function UpdateCard({ update, disabled }: {
  update: ReturnType<typeof useUpdate>;
  disabled: boolean;
}) {
  if (!isDesktop()) return null;
  const { info, checking, percent, message } = update;
  const release = info?.release;
  const installing = percent !== null;
  return (
    <section className="drawer-card" id="update-card">
      <div className="card-head">
        <span className="card-title">软件更新</span>
        <button
          type="button"
          className="btn xs"
          disabled={checking || installing}
          onClick={() => void update.check(true)}
        >
          {checking ? "正在检查…" : "检查更新"}
        </button>
      </div>
      {info && <div className="hint-line">当前版本 {info.current}</div>}
      {release && (
        <div className="card-head">
          <strong>
            新版本 {release.version}（{formatPackageSize(release.size)}）
          </strong>
          <button
            type="button"
            className="btn xs primary"
            disabled={disabled || checking || installing}
            onClick={() => void update.install()}
          >
            下载并安装
          </button>
        </div>
      )}
      {installing && (
        <div role="status">
          <progress className="update-progress" max={100} value={percent} aria-label="下载进度" />
          <div className="hint-line">{percent < 100 ? `正在下载 ${percent}%` : "正在启动安装程序…"}</div>
        </div>
      )}
      {message && (
        <div className={`hint-line ${message.error ? "err" : ""}`} role="status">
          {message.text}
        </div>
      )}
      {release && (
        <>
          {release.notes && <div className="hint-line update-notes">{release.notes}</div>}
          <div className="hint-line">
            {info.installed
              ? "安装时会断开调试器和串口并关闭软件，完成后自动重新打开。"
              : "当前是免安装版，更新会打开安装向导，装好后请改用安装版。"}
          </div>
        </>
      )}
    </section>
  );
}
