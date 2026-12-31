import { describe, it } from "node:test";
import assert from "node:assert/strict";
import {
  axisIndexAt,
  axisValueAt,
  buildTimeAxis,
  clampViewWindow,
  collectChannelPoints,
  collectTelemetryRows,
  computeSeriesRange,
  extractTelemetrySamples,
  feedJustFloatBytes,
  formatAxisNum,
  parseRawHexLogLine,
  summarizeTelemetrySeries,
  telemetryToCsv,
  type TelemetryStreams,
} from "../src/plotUtils.ts";

describe("plotUtils", () => {
  it("extracts FireWater CSV and key=val telemetry lines while ignoring prose/HEX", () => {
    assert.deepEqual(extractTelemetrySamples("1.5, -2.25, 3300"), {
      ch0: 1.5,
      ch1: -2.25,
      ch2: 3300,
    });
    assert.deepEqual(extractTelemetrySamples("motor: 10.0, 20.5"), {
      "motor.0": 10,
      "motor.1": 20.5,
    });
    assert.deepEqual(extractTelemetrySamples("adc vref=3301mV temp=-4.5C duty=50%"), {
      vref: 3301,
      temp: -4.5,
      duty: 50,
    });
    assert.equal(extractTelemetrySamples("HEX 00 00 80 7F  | ...."), null);
    assert.equal(extractTelemetrySamples("System boot complete"), null);
  });

  it("decodes split JustFloat packets from Raw HEX lines", () => {
    const f1 = new Float32Array([1.25, -3.5]);
    const rawBytes = new Uint8Array([
      ...new Uint8Array(f1.buffer),
      0x00,
      0x00,
      0x80,
      0x7f,
    ]);
    // Split mid-packet across two HEX log lines
    const firstHex =
      "HEX " +
      Array.from(rawBytes.slice(0, 6))
        .map((b) => b.toString(16).padStart(2, "0").toUpperCase())
        .join(" ") +
      " | ......";
    const secondHex =
      "HEX " +
      Array.from(rawBytes.slice(6))
        .map((b) => b.toString(16).padStart(2, "0").toUpperCase())
        .join(" ") +
      " | ......";

    const b1 = parseRawHexLogLine(firstHex)!;
    const b2 = parseRawHexLogLine(secondHex)!;
    const r1 = feedJustFloatBytes(new Uint8Array(0), [b1]);
    assert.equal(r1.frames.length, 0);
    const r2 = feedJustFloatBytes(r1.leftover, [b2]);
    assert.equal(r2.frames.length, 1);
    assert.equal(r2.frames[0].length, 2);
    assert.ok(Math.abs(r2.frames[0][0] - 1.25) < 1e-5);
    assert.ok(Math.abs(r2.frames[0][1] - -3.5) < 1e-5);
  });

  it("isolates interleaved JustFloat fragments and discards residue at an epoch change", () => {
    const streams: TelemetryStreams = new Map();
    assert.deepEqual(collectTelemetryRows([
      { id: 1, ts: 101, epoch: 1, source: "UART", text: "HEX 00 00 | .." },
      { id: 2, ts: 102, epoch: 1, source: "RTT", channel: 1, text: "HEX 00 00 00 40 00 00 80 7F | ........" },
      { id: 3, ts: 103, epoch: 1, source: "RTT", channel: 0, text: "HEX 00 00 | .." },
    ], streams), [
      { id: 2, ts: 102, values: { "RTT#1.jf0": 2 } },
    ]);
    assert.deepEqual(collectTelemetryRows([
      { id: 4, ts: 104, epoch: 1, source: "UART", text: "HEX 80 3F 00 00 80 7F | ......" },
      { id: 5, ts: 105, epoch: 2, source: "RTT", channel: 0, text: "HEX 80 3F 00 00 80 7F | ......" },
    ], streams), [
      { id: 4, ts: 104, values: { "UART.jf0": 1 } },
    ]);
  });

  it("summarizes series and exports CSV", () => {
    const samples = [
      { id: 1, ts: 1000, values: { vref: 3300, temp: 25 } },
      { id: 2, ts: 1010, values: { vref: 3310, temp: 26 } },
    ];
    const sum = summarizeTelemetrySeries(samples);
    assert.equal(sum[0].min, 3300);
    assert.equal(sum[0].max, 3310);
    const csv = telemetryToCsv(samples);
    assert.ok(csv.includes("id,ts_ms,vref,temp"));
    assert.ok(csv.includes("2,1010,3310,26"));
  });

  it("collects sparse cross-boundary points and clamps zoom windows", () => {
    const sparse = [
      { id: 1, ts: 100, values: { temp: 25.0 } },
      { id: 2, ts: 110, values: { vbat: 4180 } },
      { id: 3, ts: 120, values: { temp: 25.5 } },
      { id: 4, ts: 130, values: { vbat: 4185 } },
      { id: 5, ts: 140, values: { temp: 26.0 } },
    ];
    const pts = collectChannelPoints(sparse, 1, 3, "temp");
    assert.deepEqual(
      pts.map((p) => [p.index, p.value]),
      [
        [0, 25.0],
        [2, 25.5],
        [4, 26.0],
      ]
    );

    // Bridging across a narrow gap [3..3] keeps before+after, whereas an off-screen orphan returns []
    assert.deepEqual(
      collectChannelPoints(sparse, 3, 3, "temp").map((p) => p.index),
      [2, 4]
    );
    const withOneShot = [
      { id: 1, ts: 100, values: { tick: 994, sin: 0 } },
      { id: 2, ts: 200, values: { sin: 0.5 } },
      { id: 3, ts: 300, values: { sin: 1.0 } },
      { id: 4, ts: 400, values: { sin: 0.5 } },
    ];
    assert.deepEqual(collectChannelPoints(withOneShot, 1, 3, "tick"), []);

    assert.equal(formatAxisNum(168000000), "168.00M");
    assert.equal(formatAxisNum(3298.4), "3298.4");
    assert.deepEqual(clampViewWindow(100, -5, 1, 4), [0, 4]);
    assert.deepEqual(clampViewWindow(100, 90, 120, 4), [90, 99]);

    const r = computeSeriesRange([1200, 1200]);
    assert.ok(r.min < 1200 && r.max > 1200);
  });

  it("spreads batched samples over real time and inverts the axis", () => {
    const at = (ts: number, id: number) => ({ id, ts, values: { v: id } });
    // 三个样本同批到达，随后断流 10 秒，再来一批两个。
    const samples = [at(1000, 1), at(1030, 2), at(1030, 3), at(1030, 4), at(11030, 5), at(11030, 6)];
    const axis = buildTimeAxis(samples);
    assert.deepEqual(Array.from(axis).map((v) => Math.round(v)), [1000, 1010, 1020, 1030, 11005, 11030]);
    for (let i = 1; i < axis.length; i++) assert.ok(axis[i] > axis[i - 1]);
    for (const idx of [0, 0.5, 2, 3.25, 5]) {
      assert.ok(Math.abs(axisIndexAt(axis, axisValueAt(axis, idx)) - idx) < 1e-6);
    }
    assert.equal(axisIndexAt(axis, 0), 0);
    assert.equal(axisIndexAt(axis, 1e9), 5);
    assert.equal(axisValueAt(null, 3.5), 3.5);
    // 系统时钟回拨时仍保持递增。
    const back = buildTimeAxis([at(2000, 1), at(1500, 2), at(1600, 3), at(2100, 4)]);
    for (let i = 1; i < back.length; i++) assert.ok(back[i] > back[i - 1]);
  });
});
