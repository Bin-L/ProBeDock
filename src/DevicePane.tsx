import { api, isDesktop } from "./api";
import { BoardPresets, SerialPortPicker } from "./ConnectionSettings";
import { DeviceManager } from "./DevicePanel";
import { Check, Field, More, Section } from "./ui";
import type { Workbench } from "./workbench";

/** 一颗芯片的型号与连接方式。 */
export function DevicePane({ w }: { w: Workbench }) {
  const { cfg, patchCfg, daemonStatus: st, busy } = w;
  const probes = st?.probes ?? [];
  const usb = st?.environment.usb_probes ?? [];
  const probeOn = Boolean(st?.jlink.connected || st?.jlink.rtt_active);
  const uartOn = Boolean(st?.uart.active);
  const dtr = st?.uart.dtr ?? cfg.uart_dtr;
  const rts = st?.uart.rts ?? cfg.uart_rts;
  return (
    <>
      <Section title={w.activeDevice ? `${w.activeDevice} 的芯片` : "芯片"}>
        <Field
          id="cfg-device"
          label="型号"
          hint={
            w.isEspChip
              ? "平时只开串口就够。要下断点、读变量时再连接调试器：S3、C3、C5、C6、H2、P4 用芯片自带的 USB 口，ESP32、S2、C2 要外接 JTAG。连接期间看门狗关闭，崩溃会停在出错处。"
              : "选择工程后会自动填写"
          }
        >
          <input
            id="cfg-device"
            className="text-input mono"
            placeholder="如 STM32H563ZI 或 ESP32-S3"
            value={cfg.device ?? ""}
            onChange={(e) => patchCfg({ device: e.target.value || null })}
          />
        </Field>
      </Section>

      <Section
        title="调试器"
        actions={
          <>
            <button type="button" className="btn quiet" onClick={() => void w.refreshStatus(true, true)}>
              重新扫描
            </button>
            {probeOn ? (
              <button type="button" className="btn" disabled={Boolean(busy)} onClick={() => void w.handleDisconnectJlink()}>
                断开
              </button>
            ) : (
              <button type="button" className="btn" disabled={Boolean(busy)} onClick={() => void w.handleConnectJlink()}>
                {busy === "connectJlink" ? "连接中…" : "连接"}
              </button>
            )}
          </>
        }
      >
        <Field id="cfg-probe" label="使用哪个调试器">
          <select
            id="cfg-probe"
            className="select-input"
            value={cfg.probe_serial ?? ""}
            onChange={(e) => {
              const val = e.target.value || null;
              const chosen = probes.find((p) => (p.serial_number || p.id) === val || p.id === val);
              patchCfg({ probe_serial: val, ...(chosen ? { probe_backend: chosen.backend } : {}) });
            }}
          >
            <option value="">自动选择</option>
            {probes.map((p) => (
              <option key={p.id} value={p.backend === "jlink_dll" && p.serial_number ? p.serial_number : p.id}>
                {p.product} · {p.serial_number ?? p.id}
              </option>
            ))}
          </select>
        </Field>

        {st?.jlink.last_error && !probeOn && <div className="notice-box err">{st.jlink.last_error}</div>}
        {usb
          .filter((u) => u.health !== "ok")
          .map((u, i) => (
            <div key={`${u.hardware_id}-${i}`} className={`notice-box ${u.health === "error" ? "err" : "warn"}`}>
              <strong>{u.name}</strong>
              {u.hint}
            </div>
          ))}
        {st && probes.length === 0 && usb.length === 0 && (
          <div className="hint">没有检测到调试器。插好 ST-Link、J-Link 或 CMSIS-DAP 后点「重新扫描」；只看串口日志不需要它。</div>
        )}

        <More title="调试器高级设置" hint="接口、速度、RTT">
          <Field id="cfg-backend" label="驱动方式">
            <select
              id="cfg-backend"
              className="select-input"
              value={cfg.probe_backend ?? "auto"}
              onChange={(e) => patchCfg({ probe_backend: e.target.value })}
            >
              <option value="auto">自动</option>
              <option value="jlink_dll">SEGGER J-Link DLL 直连</option>
              <option value="probe_rs">probe-rs（ST-Link、CMSIS-DAP、ESP32）</option>
            </select>
          </Field>
          <div className="grid-2">
            <Field id="cfg-iface" label="接口">
              <select
                id="cfg-iface"
                className="select-input"
                value={cfg.interface}
                disabled={w.isEspChip}
                onChange={(e) => patchCfg({ interface: e.target.value })}
              >
                <option value="SWD">SWD</option>
                <option value="JTAG">JTAG</option>
              </select>
            </Field>
            <Field id="cfg-speed" label="速度 (kHz)">
              <input
                id="cfg-speed"
                type="number"
                className="text-input mono"
                value={cfg.speed_khz}
                onChange={(e) => patchCfg({ speed_khz: Number(e.target.value) || 4000 })}
              />
            </Field>
          </div>
          {!w.isEspChip && (
            <>
              <div className="grid-2">
                <Field id="cfg-rtt-mode" label="RTT 日志">
                  <select
                    id="cfg-rtt-mode"
                    className="select-input"
                    value={cfg.rtt_mode}
                    onChange={(e) => patchCfg({ rtt_mode: e.target.value })}
                  >
                    <option value="direct">直接读取</option>
                    <option value="telnet">经 Telnet 转发</option>
                    <option value="off">关闭</option>
                  </select>
                </Field>
                {cfg.rtt_mode === "telnet" && (
                  <Field id="cfg-telnet" label="Telnet 端口">
                    <input
                      id="cfg-telnet"
                      type="number"
                      className="text-input mono"
                      value={cfg.rtt_telnet_port}
                      onChange={(e) => patchCfg({ rtt_telnet_port: Number(e.target.value) || 19021 })}
                    />
                  </Field>
                )}
              </div>
              <Field id="cfg-rtt-addr" label="RTT 控制块地址" hint="留空时从固件符号里自动查找">
                <input
                  id="cfg-rtt-addr"
                  className="text-input mono"
                  placeholder="自动"
                  value={cfg.rtt_address ?? ""}
                  onChange={(e) => patchCfg({ rtt_address: e.target.value || null })}
                />
              </Field>
            </>
          )}
        </More>
      </Section>

      <Section
        title="串口"
        actions={
          uartOn ? (
            <button type="button" className="btn" disabled={Boolean(busy)} onClick={() => void w.handleDisconnectUart()}>
              关闭
            </button>
          ) : (
            <button type="button" className="btn" disabled={Boolean(busy)} onClick={() => void w.handleConnectUart()}>
              {busy === "connectUart" ? "打开中…" : "打开"}
            </button>
          )
        }
      >
        <SerialPortPicker
          value={cfg.uart_port}
          selectPort={(port) => patchCfg({ uart_port: port })}
          live={w.mode === "live" && st !== null}
          fallback={st?.environment.serial_ports ?? []}
        />
        <Field id="cfg-baud" label="波特率">
          <input
            id="cfg-baud"
            type="number"
            className="text-input mono"
            list="baud-presets"
            value={cfg.uart_baud}
            onChange={(e) => patchCfg({ uart_baud: Number(e.target.value) || 115200 })}
          />
          <datalist id="baud-presets">
            {[9600, 57600, 115200, 460800, 921600, 1500000, 2000000].map((b) => (
              <option key={b} value={b} />
            ))}
          </datalist>
        </Field>
        <More title="串口高级设置" hint={`${cfg.uart_data_bits}${cfg.uart_parity}${cfg.uart_stop_bits}`}>
          <div className="grid-2">
            <Field id="cfg-db" label="数据位">
              <select id="cfg-db" className="select-input" value={cfg.uart_data_bits}
                onChange={(e) => patchCfg({ uart_data_bits: Number(e.target.value) })}>
                <option value={8}>8</option>
                <option value={7}>7</option>
              </select>
            </Field>
            <Field id="cfg-sb" label="停止位">
              <select id="cfg-sb" className="select-input" value={cfg.uart_stop_bits}
                onChange={(e) => patchCfg({ uart_stop_bits: Number(e.target.value) })}>
                <option value={1}>1</option>
                <option value={2}>2</option>
              </select>
            </Field>
            <Field id="cfg-par" label="校验">
              <select id="cfg-par" className="select-input" value={cfg.uart_parity}
                onChange={(e) => patchCfg({ uart_parity: e.target.value })}>
                <option value="N">无</option>
                <option value="E">偶校验</option>
                <option value="O">奇校验</option>
              </select>
            </Field>
            <Field id="cfg-fc" label="流控">
              <select id="cfg-fc" className="select-input" value={cfg.uart_flow_control}
                onChange={(e) => patchCfg({ uart_flow_control: e.target.value })}>
                <option value="none">无</option>
                <option value="rtscts">RTS/CTS</option>
              </select>
            </Field>
          </div>
          <div className="row">
            <button type="button" className="btn" aria-pressed={dtr} onClick={() => void w.toggleUartLine("dtr")}>
              DTR
            </button>
            <button type="button" className="btn" aria-pressed={rts} onClick={() => void w.toggleUartLine("rts")}>
              RTS
            </button>
            <button
              type="button"
              className="btn"
              disabled={!uartOn || Boolean(busy)}
              title={uartOn ? "拉低 RTS 100 毫秒，复位接了自动下载电路的板子" : "请先打开串口"}
              onClick={() => void w.runAction("rtsReset", async () => { await api.targetControl("uart_rts_reset"); })}
            >
              用 RTS 复位
            </button>
          </div>
        </More>
      </Section>

      <Section title="调试时的保护">
        <Check
          id="cfg-no-halt"
          label="不自动暂停芯片"
          hint="电机、电源类设备建议打开：AI 抓快照或等待日志超时时不会停住芯片，手动查看死机现场不受影响。"
          checked={Boolean(cfg.no_auto_halt)}
          onChange={(v) => patchCfg({ no_auto_halt: v })}
        />
      </Section>

      {w.mode === "live" && (
        <DeviceManager config={cfg} devices={w.devices} disabled={Boolean(busy)} onAction={w.handleDeviceAction} />
      )}
      <Section title="其他">
        <BoardPresets config={cfg} apply={patchCfg} disabled={Boolean(busy)} />
        <More title="外部电源脚本" hint="让 AI 能给板子断电重启">
          <Field id="cfg-power-cmd" label="命令" hint="{action} 会换成 on、off 或 cycle。填写后代替 J-Link 的 5V 供电。">
            <input
              id="cfg-power-cmd"
              className="text-input mono"
              placeholder="python power.py {action}"
              value={cfg.power_cycle_cmd ?? ""}
              onChange={(e) => patchCfg({ power_cycle_cmd: e.target.value || null })}
            />
          </Field>
        </More>
      </Section>
    </>
  );
}

/** 文件路径输入：可手输，桌面端可浏览。 */
export function PathInput({ id, value, placeholder, onChange, onPick }: {
  id: string;
  value: string | null | undefined;
  placeholder?: string;
  onChange: (value: string | null) => void;
  onPick: () => void;
}) {
  return (
    <div className="input-row">
      <input
        id={id}
        className="text-input mono"
        placeholder={placeholder}
        value={value ?? ""}
        onChange={(e) => onChange(e.target.value || null)}
      />
      {isDesktop() && (
        <button type="button" className="btn" onClick={onPick}>
          浏览
        </button>
      )}
    </div>
  );
}
