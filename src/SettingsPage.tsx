import { useEffect, useState, type ReactNode } from "react";
import { version } from "../package.json";
import { isDesktop } from "./api";
import { PathInput } from "./DevicePane";
import { mcpCommandPath } from "./projectConfig";
import { CopyButton, Field, Icon, Section, TabList } from "./ui";
import { UpdateSection } from "./UpdatePanel";
import type { ColorSchemePref, SettingsSection, Workbench } from "./workbench";
import { mcpSnippets } from "./workbenchRules";

const SECTIONS: [SettingsSection, string][] = [
  ["general", "外观"],
  ["recording", "日志录制"],
  ["tools", "工具路径"],
  ["ai", "AI 接入"],
  ["about", "关于与更新"],
];

export function SettingsPage({ w, section }: { w: Workbench; section: SettingsSection }) {
  const { setSettings } = w;
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => e.key === "Escape" && setSettings(null);
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [setSettings]);
  return (
    <div className="settings" onBlur={() => window.setTimeout(() => void w.autoSave())}>
      <nav className="settings-nav" aria-label="设置分类">
        {SECTIONS.map(([key, label]) => (
          <button key={key} type="button" aria-current={section === key ? "page" : undefined} onClick={() => setSettings(key)}>
            {label}
            {key === "about" && w.update.info?.release && <span className="rail-badge" aria-label="有新版本" />}
          </button>
        ))}
      </nav>
      <div className="settings-body">
        <div className="settings-content">
          {section === "general" && <General w={w} />}
          {section === "recording" && <Recording w={w} />}
          {section === "tools" && <Tools w={w} />}
          {section === "ai" && <AiAccess w={w} />}
          {section === "about" && <About w={w} />}
        </div>
        <button type="button" className="btn quiet icon-btn settings-close" aria-label="关闭设置" title="关闭设置 (Esc)" onClick={() => setSettings(null)}>
          <Icon name="close" />
        </button>
      </div>
    </div>
  );
}

function General({ w }: { w: Workbench }) {
  return (
    <>
      <Section title="外观">
        <Field id="cfg-theme" label="主题">
          <select
            id="cfg-theme"
            className="select-input"
            value={w.colorScheme}
            onChange={(e) => w.setColorScheme(e.target.value as ColorSchemePref)}
          >
            <option value="dark">深色</option>
            <option value="light">浅色</option>
            <option value="light dark">跟随系统</option>
          </select>
        </Field>
      </Section>
      <Section title="演示数据">
        <div className="hint">没有接硬件时，用模拟日志了解界面和波形功能。</div>
        <div className="row">
          <button
            type="button"
            className="btn"
            onClick={() => {
              w.setMode(w.mode === "demo" ? "live" : "demo");
              w.setSettings(null);
            }}
          >
            {w.mode === "demo" ? "退出演示" : "查看演示"}
          </button>
        </div>
      </Section>
    </>
  );
}

function Recording({ w }: { w: Workbench }) {
  const saved = w.cfg.recordings_max_mb ?? 0;
  const [limit, setLimit] = useState(String(saved));
  useEffect(() => setLimit(String(saved)), [saved]);
  const next = Math.max(0, Math.floor(Number(limit) || 0));
  return (
    <Section title="日志录制">
      <div className="hint">收到的日志都会自动存到本机，在左侧「录制」里查看。</div>
      <Field id="cfg-rec-max" label="占用空间上限 (MB)" hint="0 表示不限制。超过上限时从最早的录制开始删除，点「应用」后立即生效。">
        <form
          className="input-row narrow"
          onSubmit={(e) => {
            e.preventDefault();
            // 先离开输入框，自动保存才会执行。
            e.currentTarget.querySelector("input")?.blur();
            w.patchCfg({ recordings_max_mb: next });
          }}
        >
          <input
            id="cfg-rec-max"
            className="text-input mono"
            type="number"
            min={0}
            value={limit}
            onChange={(e) => setLimit(e.target.value)}
          />
          <button type="submit" className="btn" disabled={next === saved}>应用</button>
        </form>
      </Field>
      <Field
        id="cfg-banner"
        label="识别设备重启的日志"
        hint="填固件每次启动必定打印的一行，支持正则。留空时识别常见的启动信息。"
      >
        <input
          id="cfg-banner"
          className="text-input mono"
          placeholder="如 Booting|reset reason"
          value={w.cfg.boot_banner_regex ?? ""}
          onChange={(e) => w.patchCfg({ boot_banner_regex: e.target.value || null })}
        />
      </Field>
      {w.daemonStatus?.session.file && (
        <Value label="正在写入">{w.daemonStatus.session.file}</Value>
      )}
    </Section>
  );
}

function Value({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="loc">
      <span className="hint">{label}</span>
      <span className="mono">{children}</span>
    </div>
  );
}

function Tools({ w }: { w: Workbench }) {
  const { cfg, patchCfg } = w;
  const env = w.daemonStatus?.environment;
  const t = env?.tooling;
  const found: [string, string | null | undefined][] = [
    ["J-Link", env?.jlink.dll_path ?? env?.jlink.dir],
    ["Keil MDK", env?.keil.uv4_path],
    ["IAR", t?.iarbuild_path],
    ["CMake", t?.cmake_path],
    ["Ninja", t?.ninja_path],
    ["Arm GCC", t?.arm_gcc_path],
    ["CMSIS-Toolbox", t?.cbuild_path],
    ["STM32CubeCLT", t?.cube_clt_dir],
    ["Cargo", t?.cargo_path],
  ];
  return (
    <>
      <Section title="工具路径">
        <div className="hint">平时不用填，会自动查找。找不到或装了多个版本时再指定。</div>
        <Field id="cfg-uv4" label="Keil (UV4.exe)">
          <PathInput
            id="cfg-uv4"
            value={cfg.uv4_path}
            placeholder="自动"
            onChange={(v) => patchCfg({ uv4_path: v })}
            onPick={() => void w.pickAndApply("uv4")}
          />
        </Field>
        <Field id="cfg-jlink-dir" label="J-Link 安装目录">
          <PathInput
            id="cfg-jlink-dir"
            value={cfg.jlink_dir}
            placeholder="自动"
            onChange={(v) => patchCfg({ jlink_dir: v })}
            onPick={() => void w.pickAndApply("jlink_dir")}
          />
        </Field>
        <Field id="cfg-idf" label="ESP-IDF 目录">
          <input
            id="cfg-idf"
            className="text-input mono"
            placeholder="自动"
            value={cfg.idf_path ?? ""}
            onChange={(e) => patchCfg({ idf_path: e.target.value || null })}
          />
        </Field>
      </Section>
      <Section
        title="本机找到的工具"
        actions={<button type="button" className="btn" onClick={() => void w.refreshStatus(true, true)}>重新查找</button>}
      >
        {found.map(([name, path]) => (
          <Value key={name} label={name}>{path ?? <span className="hint">没有找到</span>}</Value>
        ))}
      </Section>
    </>
  );
}

const CLIENTS = [["claude", "Claude Code"], ["codex", "Codex"], ["json", "Cursor 等"]] as const;

function AiAccess({ w }: { w: Workbench }) {
  const [client, setClient] = useState<(typeof CLIENTS)[number][0]>("claude");
  const text = mcpSnippets(mcpCommandPath(w.daemonStatus?.exe_path))[client];
  const where = {
    claude: "在终端里运行一次。",
    codex: "加到用户目录下的 .codex/config.toml。",
    json: "加到 Cursor 等工具的 MCP 配置文件。",
  }[client];
  return (
    <Section title="AI 接入" actions={<CopyButton label="复制" ariaLabel="复制接入内容" getText={() => text} />}>
      <div className="hint">接入后，AI 可以直接编译、烧录、看日志和读取死机现场，并知道当前芯片支持哪些操作。</div>
      <TabList label="AI 工具" tabs={CLIENTS} value={client} onChange={setClient} />
      <pre className="code">{text}</pre>
      <div className="hint">{where}</div>
    </Section>
  );
}

function About({ w }: { w: Workbench }) {
  return (
    <>
      {isDesktop() ? (
        <UpdateSection update={w.update} disabled={w.working} />
      ) : (
        <Section title="软件更新">
          <div className="hint">浏览器里不能更新，请打开 ProbeDock 桌面软件。</div>
        </Section>
      )}
      <Section title="关于">
        <Value label="版本">{w.update.info?.current ?? version}</Value>
        {w.daemonStatus && <Value label="配置文件">{w.daemonStatus.config_path}</Value>}
      </Section>
    </>
  );
}
