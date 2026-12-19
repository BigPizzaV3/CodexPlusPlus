import test from "node:test";
import assert from "node:assert/strict";
import { resetProgress } from "./quota-reset-progress.ts";

const now = Date.UTC(2026, 11, 18);
const day = 86400000;

test("reset marker tracks elapsed time independently of usage", () => {
  const window = { windowMinutes: 300, usedPercent: 28, resetsAtMs: now + 150 * 60000 };
  assert.equal(resetProgress(window, now), 50);
  assert.equal(resetProgress(window, now + day), null);
  assert.equal(resetProgress({ ...window, windowMinutes: null }, now), null);
});
