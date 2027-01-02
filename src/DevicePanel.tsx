import { useState } from "react";
import { nextDeviceNames, type DeviceAction } from "./devices";
import type { AppConfig, DeviceSummary } from "./types";
import { Section } from "./ui";

/** 顶部栏的设备切换。没有添加设备时不显示，单设备用法与以前一样。 */
export function DeviceTabs({ devices, disabled, onSwitch }: {
  devices: DeviceSummary[];
  disabled: boolean;
  onSwitch: (name: string) => void;
}) {
  if (devices.length === 0) return null;
  return (
    <div className="device-tabs" role="group" aria-label="切换设备">
      {devices.map((d) => {
        const links = [d.holds_probe && "探针", d.holds_uart && "串口"].filter(Boolean).join("、");
        return (
          <button
            key={d.name}
            type="button"
            className={`btn ${d.active ? "active" : ""}`}
            aria-pressed={d.active}
            disabled={disabled && !d.active}
            title={`${d.device ?? "未设置芯片"}${links ? ` · 正在使用${links}` : ""}`}
            onClick={() => !d.active && onSwitch(d.name)}
          >
            {links && <span className="dot ok" aria-hidden="true" />}
            {d.name}
          </button>
        );
      })}
    </div>
  );
}

export function DeviceManager({ config, devices, disabled, onAction }: {
  config: AppConfig;
  devices: DeviceSummary[];
  disabled: boolean;
  onAction: (action: DeviceAction) => Promise<boolean>;
}) {
  const [adding, setAdding] = useState(false);
  const [name, setName] = useState("");
  const [currentName, setCurrentName] = useState("");
  const [renaming, setRenaming] = useState<string | null>(null);
  const [newName, setNewName] = useState("");
  const first = devices.length === 0;

  const openAdd = () => {
    const suggested = nextDeviceNames(config, devices.map((d) => d.name));
    setName(suggested.added);
    setCurrentName(suggested.current);
    setAdding(true);
  };

  return (
    <Section
      title={first ? "多颗芯片" : "产品里的芯片"}
      actions={
        !adding && (
          <button type="button" className="btn" disabled={disabled} onClick={openAdd}>
            添加
          </button>
        )
      }
    >
      {first && !adding && (
        <div className="hint">
          板子上不止一颗芯片（如 ESP32-S3 + STM32）时在这里添加，各自保存工程和连接方式，日志也会分开标注。
        </div>
      )}

      {devices.map((d) =>
        renaming === d.name ? (
          <form
            key={d.name}
            className="input-row"
            onSubmit={(e) => {
              e.preventDefault();
              void onAction({ action: "rename", name: d.name, new_name: newName.trim() }).then(
                (ok) => ok && setRenaming(null)
              );
            }}
          >
            <input
              className="text-input"
              aria-label={`「${d.name}」的新名称`}
              value={newName}
              maxLength={20}
              autoFocus
              onChange={(e) => setNewName(e.target.value)}
            />
            <button type="submit" className="btn primary" disabled={disabled || !newName.trim()}>
              确定
            </button>
            <button type="button" className="btn" onClick={() => setRenaming(null)}>
              取消
            </button>
          </form>
        ) : (
          <div key={d.name} className="device-row">
            <span className="device-row-name">
              <strong>{d.name}</strong>
              {d.active && <span className="hint ok">当前</span>}
              <span className="hint">
                {d.device ?? "未设置芯片"}
                {d.uart_port ? ` · ${d.uart_port}` : ""}
              </span>
            </span>
            <button
              type="button"
              className="btn"
              disabled={disabled}
              onClick={() => {
                setNewName(d.name);
                setRenaming(d.name);
              }}
            >
              改名
            </button>
            {devices.length > 1 && (
              <button
                type="button"
                className="btn"
                disabled={disabled}
                onClick={() => {
                  if (window.confirm(`删除设备「${d.name}」的设置？工程文件和固件不受影响。`)) {
                    void onAction({ action: "remove", name: d.name });
                  }
                }}
              >
                删除
              </button>
            )}
          </div>
        )
      )}

      {adding && (
        <form
          onSubmit={(e) => {
            e.preventDefault();
            void onAction({
              action: "add",
              name: name.trim(),
              current_name: first ? currentName.trim() : undefined,
            }).then((ok) => ok && setAdding(false));
          }}
        >
          {first && (
            <div className="field">
              <label htmlFor="device-current">现有设置属于哪个设备</label>
              <input
                id="device-current"
                className="text-input"
                value={currentName}
                maxLength={20}
                onChange={(e) => setCurrentName(e.target.value)}
              />
            </div>
          )}
          <div className="field">
            <label htmlFor="device-name">新设备名称</label>
            <input
              id="device-name"
              className="text-input"
              value={name}
              maxLength={20}
              onChange={(e) => setName(e.target.value)}
            />
          </div>
          <div className="row">
            <button
              type="submit"
              className="btn primary"
              disabled={disabled || !name.trim() || (first && !currentName.trim())}
            >
              添加
            </button>
            <button type="button" className="btn" onClick={() => setAdding(false)}>
              取消
            </button>
          </div>
        </form>
      )}
    </Section>
  );
}
