import { describe, it } from "node:test";
import assert from "node:assert/strict";
import { mcpCommandPath, normalizeProjectPath, projectPatch } from "../src/projectConfig.ts";
import type { AppConfig } from "../src/types.ts";

const cfg = {
  project_path: "D:\\new\\b.uvprojx",
  target_name: "Release",
  device: "STM32F407ZG",
  rtt_address: "0x20000400",
  svd_path: "D:\\svd\\STM32F407.svd",
  custom_firmware_path: "D:\\old\\a.hex",
} as AppConfig;

describe("projectConfig", () => {
  it("drops every field that belonged to the previous project", () => {
    const patch = projectPatch(cfg, "D:\\old\\a.uvprojx", "D:\\new\\b.uvprojx", [
      { name: "App", device: "STM32G431CB" },
    ]);
    assert.deepEqual(patch, {
      project_path: "D:\\new\\b.uvprojx",
      target_name: "App",
      device: "STM32G431CB",
      rtt_address: null,
      svd_path: null,
      custom_firmware_path: null,
    });
    // 新工程没有声明芯片时留空，不能沿用旧芯片。
    assert.equal(projectPatch(cfg, "a", "b", [{ name: "debug" }]).device, null);
    assert.ok(!("custom_firmware_path" in projectPatch(cfg, "a", "b", [], [], true)));
  });

  it("keeps user choices when re-inspecting the same project", () => {
    const targets = [{ name: "Debug", device: "X" }, { name: "Release", device: "X" }];
    const patch = projectPatch(cfg, "d:/NEW/b.uvprojx", "D:\\new\\b.uvprojx", targets);
    assert.deepEqual(patch, {
      project_path: "D:\\new\\b.uvprojx",
      target_name: "Release",
      device: "STM32F407ZG",
    });
    const gone = projectPatch({ ...cfg, target_name: "Removed" }, "p", "p", targets);
    assert.equal(gone.target_name, "Debug");
    const preset = projectPatch({ ...cfg, target_name: "rel::app" }, "p", "p", targets, ["rel"]);
    assert.equal(preset.target_name, "rel::app");
  });

  it("builds an absolute MCP command path", () => {
    assert.equal(mcpCommandPath("E:\\PD\\trace-capture.exe"), "E:\\PD\\trace-capture.exe");
    assert.equal(mcpCommandPath("E:\\PD\\ProbeDock.exe"), "E:\\PD\\trace-capture.exe");
    assert.equal(normalizeProjectPath("D:\\A\\"), "d:/a");
  });
});
