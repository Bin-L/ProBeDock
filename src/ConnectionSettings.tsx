import { useEffect, useState } from "react";
import { api } from "./api";
import { PRESET_KEY, parsePresets, savePreset, type BoardPreset } from "./boardPresets";
import type { AppConfig, SerialPortInfo } from "./types";

export function BoardPresets({ config, apply, disabled }: {
  config: AppConfig;
  apply: (patch: Partial<AppConfig>) => void;
  disabled: boolean;
}) {
  const [presets, setPresets] = useState<BoardPreset[]>(() => {
    try { return parsePresets(localStorage.getItem(PRESET_KEY)); }
    catch { return []; }
  });
  const [selected, setSelected] = useState("");
  const [name, setName] = useState("");
  const [feedback, setFeedback] = useState("");
  const preset = presets.find((p) => p.name === selected);

  const commit = (next: BoardPreset[], selection: string, message: string) => {
    localStorage.setItem(PRESET_KEY, JSON.stringify(next));
    setPresets(next);
    setSelected(selection);
    setName(selection);
    setFeedback(message);
  };
  const save = (update: boolean) => {
    try {
      commit(savePreset(presets, name, config, update && preset ? preset.name : undefined),
        name.trim(), "预设已保存在本机");
    } catch (e) {
      setFeedback(e instanceof Error ? e.message : "无法保存预设");
    }
  };

  return (
    <details className="drawer-card preset-disclosure" aria-labelledby="board-preset-heading">
      <summary className="card-head preset-summary">
        <span className="card-title" id="board-preset-heading">板卡连接预设</span>
        <span className="hint-line">
          {preset
            ? preset.name
            : presets.length > 0
              ? `${presets.length} 个预设`
              : "点击展开"}
        </span>
      </summary>
      <div className="preset-body">
        <div className="field">
          <label htmlFor="board-preset">已保存的预设</label>
          <select id="board-preset" className="select-input" value={selected} onChange={(e) => {
            setSelected(e.target.value);
            setName(e.target.value);
            setFeedback("");
          }}>
            <option value="">选择预设</option>
            {presets.map((p) => <option key={p.name} value={p.name}>{p.name}</option>)}
          </select>
        </div>
        <div className="field">
          <label htmlFor="board-preset-name">预设名称</label>
          <input id="board-preset-name" className="text-input" value={name} maxLength={40}
            placeholder="如 STM32 开发板" onChange={(e) => setName(e.target.value)} />
        </div>
        <div className="toolbar-row" style={{ flexWrap: "wrap" }}>
          <button type="button" className="btn xs" disabled={disabled || !preset} onClick={() => {
            if (!preset) return;
            apply(preset.connection);
            setFeedback("已填入连接参数，未连接硬件");
          }}>载入</button>
          <button type="button" className="btn xs" disabled={disabled || !name.trim()}
            onClick={() => save(false)}>另存当前</button>
          <button type="button" className="btn xs" disabled={disabled || !preset || !name.trim()}
            onClick={() => save(true)}>更新</button>
          <button type="button" className="btn xs" disabled={!preset} onClick={() => {
            if (!preset || !window.confirm(`删除预设「${preset.name}」？`)) return;
            try { commit(presets.filter((p) => p.name !== preset.name), "", "预设已删除"); }
            catch { setFeedback("无法删除预设"); }
          }}>删除</button>
        </div>
        <div className="hint-line" role="status">{feedback || "保存串口、波特率和 RTT 等连接参数；载入不会改变当前采集。"}</div>
      </div>
    </details>
  );
}

export function SerialPortPicker({ value, selectPort, live, fallback }: {
  value: string | null;
  selectPort: (port: string | null) => void;
  live: boolean;
  fallback: SerialPortInfo[];
}) {
  const [ports, setPorts] = useState<SerialPortInfo[] | null>(null);
  const [failed, setFailed] = useState(false);
  const [refresh, setRefresh] = useState(0);

  useEffect(() => {
    if (!live) return;
    let stopped = false;
    let timer: number | undefined;
    const scan = async () => {
      try {
        const next = await api.listSerialPorts();
        if (!stopped) {
          setPorts(next.ports);
          setFailed(false);
        }
      } catch {
        if (!stopped) setFailed(true);
      } finally {
        if (!stopped) timer = window.setTimeout(scan, 3000);
      }
    };
    void scan();
    return () => {
      stopped = true;
      window.clearTimeout(timer);
    };
  }, [live, refresh]);

  const items = ports ?? fallback;
  const current = items.find((p) => p.port.toUpperCase() === value?.toUpperCase());
  return (
    <div className="field">
      <label htmlFor="cfg-com">COM 串口</label>
      <div className="input-row">
        <select id="cfg-com" className="select-input" value={current?.port ?? value ?? ""}
          onChange={(e) => selectPort(e.target.value || null)}>
          <option value="">不启用串口</option>
          {items.map((p) => <option key={p.port} value={p.port}>{p.friendly_name}</option>)}
          {value && !current && <option value={value}>{value}{ports && !failed ? "（未发现）" : ""}</option>}
        </select>
        <button type="button" className="btn xs" disabled={!live}
          onClick={() => setRefresh((seq) => seq + 1)}>刷新 COM</button>
      </div>
      <div className="hint-line" role="status">
        {!live ? "实时模式启动后自动扫描" : failed ? "扫描失败，保留上次结果" :
          ports === null ? "正在扫描串口…" : items.length ? "" : "未发现串口"}
      </div>
    </div>
  );
}
