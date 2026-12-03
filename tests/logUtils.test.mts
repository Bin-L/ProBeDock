import test from "node:test";
import assert from "node:assert/strict";
import {
  buildMatcher,
  filterRows,
  findMatchIndices,
  formatDeltaMs,
  isEpochBanner,
  levelOf,
  parseAnsiSegments,
} from "../src/logUtils.ts";
import type { Row } from "../src/types.ts";

test("parseAnsiSegments handles SGR foreground, bold, reset, and strip-safe non-SGR", () => {
  const segs = parseAnsiSegments("ok \x1b[1;31mFAULT\x1b[0m \x1b[2Jdone");
  assert.deepEqual(segs, [
    { text: "ok ", fg: undefined, bg: undefined, bold: undefined, dim: undefined },
    { text: "FAULT", fg: "red", bg: undefined, bold: true, dim: undefined },
    { text: " ", fg: undefined, bg: undefined, bold: undefined, dim: undefined },
    { text: "done", fg: undefined, bg: undefined, bold: undefined, dim: undefined },
  ]);
});

test("filterRows and findMatchIndices support regex, exclude, and epoch banners", () => {
  const rows: Row[] = [
    { id: 1, ts: 1000, epoch: 1, source: "SYS", text: "=== EPOCH 1 ===" },
    { id: 2, ts: 1015, epoch: 1, source: "RTT", channel: 0, text: "boot ok" },
    { id: 3, ts: 1040, epoch: 1, source: "RTT", channel: 0, text: "WARN sensor noisy" },
    { id: 4, ts: 1200, epoch: 1, source: "UART", text: "ERROR dma timeout" },
    { id: 5, ts: 2500, epoch: 2, source: "RTT", channel: 1, text: "adc sample=42" },
  ];

  assert.equal(isEpochBanner(rows[0]), true);
  assert.equal(levelOf(rows[3]), "ERROR");
  assert.equal(formatDeltaMs(1040, 1015), "+25ms");
  assert.equal(formatDeltaMs(2500, 1000), "+1.50s");

  const rttOnly = filterRows(rows, {
    sourceFilter: "RTT",
    severity: "ALL",
    keepEpochBanners: true,
  });
  assert.deepEqual(
    rttOnly.rows.map((r) => r.id),
    [1, 2, 3, 5]
  );

  const excludeNoisy = filterRows(rows, {
    exclude: "noisy",
    severity: "ALL",
  });
  assert.deepEqual(
    excludeNoisy.rows.map((r) => r.id),
    [1, 2, 4, 5]
  );

  const findHits = findMatchIndices(rows, "dma|adc", true);
  assert.equal(findHits.error, "");
  assert.deepEqual(findHits.indices, [3, 4]);

  const badRegex = buildMatcher("[unclosed", true);
  assert.equal(badRegex.ok, false);

  const blankRows: Row[] = [
    ...rows,
    { id: 6, ts: 2600, epoch: 2, source: "RTT", channel: 0, text: "   " },
  ];
  const hiddenBlank = filterRows(blankRows, { hideEmpty: true, severity: "ALL" });
  assert.equal(hiddenBlank.rows.some((r) => r.id === 6), false);
  const shownBlank = filterRows(blankRows, { hideEmpty: false, severity: "ALL" });
  assert.equal(shownBlank.rows.some((r) => r.id === 6), true);
});
