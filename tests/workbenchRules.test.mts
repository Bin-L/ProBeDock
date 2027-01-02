import assert from "node:assert/strict";
import { test } from "node:test";
import { baseName, defaultTxTarget, defaultViewMode, mcpSnippets, toastDuration, updateLabel } from "../src/workbenchRules.ts";

test("单颗乐鑫芯片默认只看串口，其他情况分屏", () => {
  assert.equal(defaultViewMode(true, false), "uart");
  assert.equal(defaultViewMode(true, true), "split");
  assert.equal(defaultViewMode(false, false), "split");
});

test("只有一条链路打开时发送目标跟着它，否则保持用户选择", () => {
  assert.equal(defaultTxTarget("rtt", false, true), "uart");
  assert.equal(defaultTxTarget("uart", true, false), "rtt");
  assert.equal(defaultTxTarget("uart", true, true), "uart");
  assert.equal(defaultTxTarget("rtt", false, false), "rtt");
});

test("状态栏始终写明版本和更新状态", () => {
  const s = { current: "0.0.4", latest: undefined, checking: false, failed: false };
  assert.equal(updateLabel(s), "v0.0.4 · 已是最新");
  assert.equal(updateLabel({ ...s, latest: "0.0.5", failed: true }), "v0.0.4 · 可更新到 0.0.5");
  assert.equal(updateLabel({ ...s, checking: true }), "v0.0.4 · 正在检查");
  assert.equal(updateLabel({ ...s, failed: true }), "v0.0.4 · 检查更新失败");
});

test("路径只显示最后一段", () => {
  assert.equal(baseName("D:\\work\\app.uvprojx"), "app.uvprojx");
  assert.equal(baseName("D:\\work\\panel\\"), "panel");
  assert.equal(baseName("/home/me/fw/CMakeLists.txt"), "CMakeLists.txt");
  assert.equal(baseName(null), "");
});

test("出错的通知停留更久", () => {
  assert.ok(toastDuration(["ok", "err"]) > toastDuration(["warn"]));
  assert.ok(toastDuration(["warn"]) > toastDuration(["ok"]));
});

test("AI 接入内容填入本机路径，JSON 可以解析", () => {
  const exe = "C:\\Program Files\\ProbeDock\\trace-capture.exe";
  const s = mcpSnippets(exe);
  assert.ok(s.claude.includes(`"${exe}" --mcp`));
  assert.ok(s.codex.includes(`'${exe}'`));
  assert.deepEqual(JSON.parse(s.json).mcpServers.probedock, { command: exe, args: ["--mcp"] });
});
