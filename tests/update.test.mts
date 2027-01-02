import assert from "node:assert/strict";
import { test } from "node:test";
import { formatPackageSize, updatePercent } from "../src/update.ts";

test("下载进度不会越界，没下完不显示 100%", () => {
  assert.equal(updatePercent(0, 1000), 0);
  assert.equal(updatePercent(999, 1000), 99);
  assert.equal(updatePercent(1000, 1000), 100);
  assert.equal(updatePercent(2000, 1000), 100);
  assert.equal(updatePercent(10, 0), 0);
  assert.equal(formatPackageSize(7597137), "7.2 MB");
});
