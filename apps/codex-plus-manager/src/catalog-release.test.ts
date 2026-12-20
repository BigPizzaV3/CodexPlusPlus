import assert from "node:assert/strict";
import test from "node:test";
import { releaseManagedCatalog } from "./catalog-release.ts";

const valid = { status: "ok", message: "", preview: { file: "a.json", revision: "v1" } };

test("自管模式只提交确认过的目录版本", async () => {
  const calls: Array<string | undefined> = [];
  const state = await releaseManagedCatalog(async (version) => {
    calls.push(version);
    return valid;
  }, async (file) => file === "a.json");
  assert.deepEqual(calls, [undefined, "v1"]);
  assert.equal(state, "released");
});

test("没有受管目录、取消和检测失败都不会触发写入", async () => {
  for (const preview of [null, valid.preview]) {
    const calls: Array<string | undefined> = [];
    const state = await releaseManagedCatalog(async (version) => {
      calls.push(version);
      return { ...valid, preview };
    }, async () => false);
    assert.deepEqual(calls, [undefined]);
    assert.equal(state, preview ? "cancelled" : "none");
  }
  await assert.rejects(releaseManagedCatalog(async () => ({ status: "failed", message: "read failed" }),
    async () => assert.fail()), /read failed/);
});

test("用户确认期间目录变更时不能自动重试", async () => {
  let writes = 0;
  await assert.rejects(releaseManagedCatalog(async (revision) => {
    if (!revision) return valid;
    writes++;
    return { status: "failed", message: "stale" };
  }, async () => true), /stale/);
  assert.equal(writes, 1);
});
