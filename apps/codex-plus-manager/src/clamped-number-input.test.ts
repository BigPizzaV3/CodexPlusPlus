import assert from "node:assert/strict";
import { test } from "node:test";
import { numberInputOnChange, numberInputOnCommit } from "./clamped-number-input.ts";

const body = { min: 32, max: 512 };
const timeout = { min: 120, max: 3600 };

test("request body 32–512: clearing or typing a partial/out-of-range value does not jump to min", () => {
  assert.equal(numberInputOnChange("", body.min, body.max), null);
  assert.equal(numberInputOnChange("   ", body.min, body.max), null);
  assert.equal(numberInputOnChange("abc", body.min, body.max), null);
  assert.equal(numberInputOnChange("-", body.min, body.max), null);
  assert.equal(numberInputOnChange("2", body.min, body.max), null);
  assert.equal(numberInputOnChange("31", body.min, body.max), null);
  assert.equal(numberInputOnChange("513", body.min, body.max), null);
});

test("request body 32–512: a complete in-range number commits immediately", () => {
  assert.equal(numberInputOnChange("32", body.min, body.max), 32);
  assert.equal(numberInputOnChange("128", body.min, body.max), 128);
  assert.equal(numberInputOnChange("256", body.min, body.max), 256);
  assert.equal(numberInputOnChange("512", body.min, body.max), 512);
  assert.equal(numberInputOnChange("32.4", body.min, body.max), 32);
});

test("request body 32–512: blur clamps to the documented range; empty or NaN become min", () => {
  assert.equal(numberInputOnCommit("", body.min, body.max), 32);
  assert.equal(numberInputOnCommit("abc", body.min, body.max), 32);
  assert.equal(numberInputOnCommit("2", body.min, body.max), 32);
  assert.equal(numberInputOnCommit("31", body.min, body.max), 32);
  assert.equal(numberInputOnCommit("513", body.min, body.max), 512);
  assert.equal(numberInputOnCommit("256", body.min, body.max), 256);
  assert.equal(numberInputOnCommit("31.6", body.min, body.max), 32);
});

test("timeout 120–3600: clearing or typing a partial/out-of-range value does not jump to min", () => {
  assert.equal(numberInputOnChange("", timeout.min, timeout.max), null);
  assert.equal(numberInputOnChange("1", timeout.min, timeout.max), null);
  assert.equal(numberInputOnChange("119", timeout.min, timeout.max), null);
  assert.equal(numberInputOnChange("3601", timeout.min, timeout.max), null);
  assert.equal(numberInputOnChange("NaN", timeout.min, timeout.max), null);
});

test("timeout 120–3600: a complete in-range number commits immediately; blur clamps", () => {
  assert.equal(numberInputOnChange("120", timeout.min, timeout.max), 120);
  assert.equal(numberInputOnChange("300", timeout.min, timeout.max), 300);
  assert.equal(numberInputOnChange("3600", timeout.min, timeout.max), 3600);
  assert.equal(numberInputOnChange("1e3", timeout.min, timeout.max), 1000);
  assert.equal(numberInputOnCommit("", timeout.min, timeout.max), 120);
  assert.equal(numberInputOnCommit("90", timeout.min, timeout.max), 120);
  assert.equal(numberInputOnCommit("9000", timeout.min, timeout.max), 3600);
});
