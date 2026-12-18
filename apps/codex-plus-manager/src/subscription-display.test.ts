import test from "node:test";
import assert from "node:assert/strict";
import type { GatewayPoolEntry } from "./gateway-model";
import { subscriptionName, subscriptionStatus } from "./subscription-display.ts";

const now = Date.UTC(2026, 11, 18);
const day = 86400000;
const entry: GatewayPoolEntry = {
  id: "test", name: "Test", baseUrl: "", protocol: "responses", official: true, models: [], keyCount: 0,
  account: "chatgpt", plan: "ChatGPT Free", subscriptionUntilMs: now - day,
  quota: { updatedAtMs: now, windows: [], planType: "free" },
};

test("usage downgrade corrects the generated name and keeps aliases", () => {
  assert.equal(subscriptionName(entry, "ChatGPT Plus · a@example.com"), "ChatGPT Free · a@example.com");
  assert.equal(subscriptionName(entry, "ChatGPT Work"), "ChatGPT Work");
  assert.equal(subscriptionStatus(entry, now).grace, false);
});

test("grace requires paid usage after expiry inside the retention window", () => {
  const paid = { ...entry, quota: { ...entry.quota!, planType: "plus" } };
  assert.equal(subscriptionStatus(paid, now).grace, true);
  assert.equal(subscriptionStatus({ ...paid, subscriptionUntilMs: now + day }, now).grace, false);
  assert.equal(subscriptionStatus({ ...paid, subscriptionUntilMs: now - 8 * day }, now).grace, false);
  assert.equal(subscriptionStatus({ ...paid, quota: null }, now).grace, false);
  assert.equal(subscriptionStatus(paid, now + day).grace, false);
});
