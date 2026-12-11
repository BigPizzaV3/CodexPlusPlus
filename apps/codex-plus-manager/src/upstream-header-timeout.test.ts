import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  isUpstreamHeaderTimeoutDisabled,
  normalizeUpstreamHeaderTimeoutSecs,
  toggleUpstreamHeaderTimeoutDisabled,
  UPSTREAM_HEADER_TIMEOUT_MAX_SECS,
  UPSTREAM_HEADER_TIMEOUT_MIN_SECS,
} from "./upstream-header-timeout.ts";

describe("upstreamStreamHeaderTimeoutSecs normalization (#3637)", () => {
  it("keeps null as built-in default, preserves 0 as disabled, and clamps positive values to 120..86400", () => {
    assert.equal(normalizeUpstreamHeaderTimeoutSecs(null), null);
    assert.equal(normalizeUpstreamHeaderTimeoutSecs(undefined), null);
    assert.equal(normalizeUpstreamHeaderTimeoutSecs(0), 0);
    assert.equal(normalizeUpstreamHeaderTimeoutSecs(30), UPSTREAM_HEADER_TIMEOUT_MIN_SECS);
    assert.equal(normalizeUpstreamHeaderTimeoutSecs(300), 300);
    assert.equal(normalizeUpstreamHeaderTimeoutSecs(7200), 7200);
    assert.equal(normalizeUpstreamHeaderTimeoutSecs(200_000), UPSTREAM_HEADER_TIMEOUT_MAX_SECS);
    assert.equal(normalizeUpstreamHeaderTimeoutSecs(-10), null);
    assert.equal(normalizeUpstreamHeaderTimeoutSecs(Number.NaN), null);
    assert.equal(normalizeUpstreamHeaderTimeoutSecs(Number.POSITIVE_INFINITY), null);
    assert.equal(normalizeUpstreamHeaderTimeoutSecs("7200"), null);
  });

  it("toggles between disabled (0) and built-in default (null)", () => {
    assert.equal(isUpstreamHeaderTimeoutDisabled(null), false);
    assert.equal(isUpstreamHeaderTimeoutDisabled(120), false);
    assert.equal(isUpstreamHeaderTimeoutDisabled(0), true);
    assert.equal(toggleUpstreamHeaderTimeoutDisabled(null), 0);
    assert.equal(toggleUpstreamHeaderTimeoutDisabled(300), 0);
    assert.equal(toggleUpstreamHeaderTimeoutDisabled(0), null);
  });
});
