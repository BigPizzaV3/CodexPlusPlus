import assert from "node:assert/strict";
import test from "node:test";
import { clampUsageViewport, dragUsageViewport } from "./usage-chart-viewport.ts";

test("usage viewport preserves full history and clamps to changing data", () => {
  assert.deepEqual(clampUsageViewport(120, { start: 0, end: 120 }), { start: 0, end: 120 });
  assert.deepEqual(clampUsageViewport(7, { start: 60, end: 82 }), { start: 6, end: 7 });
  assert.deepEqual(clampUsageViewport(0, { start: 60, end: 82 }), { start: 0, end: 0 });
});

test("chart panning skips sub-day movement and never goes past either end", () => {
  const original = { start: 10, end: 30 };
  assert.deepEqual(dragUsageViewport(90, original, 4, 200), original);
  assert.deepEqual(dragUsageViewport(90, original, 30, 200), { start: 13, end: 33 });
  assert.deepEqual(dragUsageViewport(90, original, -500, 200), { start: 0, end: 20 });
  assert.deepEqual(dragUsageViewport(90, original, 800, 200), { start: 70, end: 90 });
  assert.deepEqual(dragUsageViewport(90, { start: 0, end: 90 }, 200, 200), { start: 0, end: 90 });
});
