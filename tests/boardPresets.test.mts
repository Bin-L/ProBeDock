import test from "node:test";
import assert from "node:assert/strict";
import { captureConnection, parsePresets, savePreset } from "../src/boardPresets.ts";
import type { AppConfig } from "../src/types.ts";

const cfg = {
  device: "STM32F407ZG", interface: "SWD", speed_khz: 4000, probe_serial: null,
  probe_backend: "auto", rtt_mode: "telnet", rtt_telnet_port: 19821,
  rtt_address: null, rtt_framing: "line", uart_port: "COM7", uart_baud: 921600,
  uart_data_bits: 8, uart_parity: "none", uart_stop_bits: 1,
  uart_flow_control: "none", uart_framing: "line",
  uart_dtr: true, project_path: "do-not-copy", custom_build_cmd: "do-not-copy",
} as AppConfig;

test("connection preset round trips without touching project or modem lines", () => {
  const saved = savePreset([], " STM32 ", cfg);
  assert.equal(saved[0].name, "STM32");
  const [read] = parsePresets(JSON.stringify(saved));
  assert.deepEqual(read.connection, captureConnection(cfg));
  assert.equal(read.connection.uart_port, "COM7");
  assert.equal(read.connection.uart_baud, 921600);
  assert.equal(read.connection.rtt_telnet_port, 19821);
  for (const field of ["project_path", "custom_build_cmd", "uart_dtr"]) {
    assert.ok(!(field in read.connection));
  }
});

test("duplicates require explicit update; named update does not modify original", () => {
  const saved = savePreset([], "Board", cfg);
  assert.throws(() => savePreset(saved, "board", cfg));
  const updated = savePreset(saved, "Bench", { ...cfg, uart_port: "COM9" }, "Board");
  assert.equal(updated.length, 1);
  assert.equal(updated[0].name, "Bench");
  assert.equal(updated[0].connection.uart_port, "COM9");
  assert.equal(saved[0].connection.uart_port, "COM7");
});

test("invalid storage is ignored and unexpected fields cannot enter the form", () => {
  assert.deepEqual(parsePresets("not json"), []);
  const connection = { ...captureConnection(cfg), out_dir: "ignore" };
  const valid = parsePresets(JSON.stringify([
    null, { name: "Broken", connection: { ...connection, uart_baud: 0 } },
    { name: "OK", connection }, { name: "ok", connection },
  ]));
  assert.equal(valid.length, 1);
  assert.ok(!("out_dir" in valid[0].connection));
  assert.throws(() => savePreset([], "", cfg));
  assert.throws(() => savePreset([], "bad port", { ...cfg, rtt_telnet_port: 65536 }));
});
