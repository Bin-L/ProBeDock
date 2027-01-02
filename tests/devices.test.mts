import test from "node:test";
import assert from "node:assert/strict";
import { coreDebugBlocked, devicesInRows, isEsp, nextDeviceNames, sameDevice } from "../src/devices.ts";
import { filterRows, formatLogCopyLine } from "../src/logUtils.ts";
import type { Row } from "../src/types.ts";

const rows: Row[] = [
  { id: 1, ts: 1000, epoch: 1, source: "SYS", text: "session started" },
  { id: 2, ts: 1001, epoch: 1, source: "RTT", channel: 0, text: "adc=1", device: "STM32" },
  { id: 3, ts: 1002, epoch: 1, source: "UART", text: "wifi up", device: "主控 ESP32" },
  { id: 4, ts: 1003, epoch: 1, source: "SYS", text: "reset", device: "主控 ESP32" },
];

test("device filter keeps that device's rows and rows without a device", () => {
  const ids = (deviceFilter?: string) => filterRows(rows, { deviceFilter }).rows.map((r) => r.id);
  assert.deepEqual(ids(), [1, 2, 3, 4]);
  assert.deepEqual(ids("ALL"), [1, 2, 3, 4]);
  assert.deepEqual(ids("STM32"), [1, 2]);
  assert.deepEqual(ids("主控 ESP32"), [1, 3, 4]);
});

test("copied log lines name the device only when there is one", () => {
  assert.match(formatLogCopyLine(rows[1]), /\[STM32 RTT.*\] adc=1$/);
  assert.doesNotMatch(formatLogCopyLine(rows[0]), /STM32|ESP32/);
});

test("device list includes configured devices and ones only seen in the logs", () => {
  assert.deepEqual(devicesInRows(rows, ["STM32"]), ["STM32", "主控 ESP32"]);
  assert.deepEqual(devicesInRows([], []), []);
});

test("suggested names match the existing chip and never collide", () => {
  assert.deepEqual(nextDeviceNames({ device: "STM32F103C8" }, []), { current: "STM32", added: "主控 ESP32" });
  assert.deepEqual(nextDeviceNames({ device: "ESP32-S3" }, []), { current: "主控 ESP32", added: "STM32" });
  const third = nextDeviceNames({ device: "STM32F103C8" }, ["stm32", "主控 esp32", "设备 1"]);
  assert.deepEqual(third, { current: "", added: "设备 2" });
});

test("device names compare case-insensitively", () => {
  assert.equal(sameDevice("STM32", " stm32 "), true);
  assert.equal(sameDevice("STM32", "ESP32"), false);
  assert.equal(sameDevice(null, undefined), true);
});

test("debug buttons need the probe to be on this chip", () => {
  const base = { esp: true, probeConnected: false, multiDevice: true, probeDevice: null, activeDevice: "S3" };
  assert.match(coreDebugBlocked(base) ?? "", /「调试器」旁点「连接」/);
  assert.equal(coreDebugBlocked({ ...base, probeConnected: true, probeDevice: "S3" }), undefined);
  assert.match(coreDebugBlocked({ ...base, probeConnected: true, probeDevice: "H563" }) ?? "", /H563/);
  // 单设备、非 ESP32：保持可点，由守护进程给出具体错误。
  assert.equal(coreDebugBlocked({ ...base, esp: false, multiDevice: false }), undefined);
  assert.equal(isEsp("esp32s3"), true);
  assert.equal(isEsp("STM32H563ZI"), false);
});
