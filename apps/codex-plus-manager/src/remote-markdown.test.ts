import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

const source = readFileSync(new URL("../../../assets/inject/renderer-inject/80-session-share.js", import.meta.url), "utf8");
const start = source.indexOf("  function remoteMarkdownMessage(");
const end = source.indexOf("  async function exportMarkdown(", start);
assert.ok(start >= 0 && end > start);
const ref = { host_id: "ssh:demo", session_id: "thread-1" };
const user = { type: "userMessage", id: "u", content: [{ type: "text", text: "你好" }, { type: "localImage", path: "/private/image.png" }] };
const assistant = { type: "agentMessage", id: "a", text: "回复" };

type Params = { threadId: string; includeTurns?: boolean; cursor?: string | null; limit?: number };
function run(paginated: boolean, sendRequest: (method: string, params: Params) => unknown) {
  const client = { supportsPaginatedThreadHistory: () => paginated, sendRequest };
  return new Function("isSshSessionRef", "remoteSessionClient", "ref", `${source.slice(start, end)}\nreturn exportRemoteMarkdown(ref);`)(
    () => true, () => client, ref,
  );
}

test("SSH 导出按页读取并去重，超大页面缩页重试，不写入工具内容或远端路径", async () => {
  const result = await run(true, (method, { threadId, includeTurns, cursor, limit }) => {
    assert.equal(threadId, ref.session_id);
    if (method === "thread/read") {
      assert.equal(includeTurns, false);
      return { thread: { id: threadId, name: "项目/记录" } };
    }
    assert.equal(method, "thread/items/list");
    if (limit === 100) throw new Error("decoded message length too large");
    assert.equal(limit, 50);
    return cursor === null ? { data: [user], nextCursor: "next" }
      : { data: [user, { type: "commandExecution", text: "secret" }, assistant] };
  });
  assert.equal(result.status, "exported");
  assert.equal(result.filename, "项目 记录-thread-1.md");
  assert.equal(result.markdown, "# 项目/记录\n\n### User\n\n你好\n\n> Image attachment\n\n### Assistant\n\n回复\n");
});

test("SSH 导出拒绝跨主机、缺页和重复游标，不返回半份正文", async () => {
  for (const last of [{ data: [assistant], hostId: "ssh:other" }, { data: [] }, { data: [assistant], nextCursor: "again" }]) {
    const result = await run(true, (method, params) => method === "thread/read" ? { thread: { id: ref.session_id } }
      : params.cursor === null ? { data: [user], nextCursor: "again" } : last);
    assert.equal(result.status, "failed");
    assert.equal(result.markdown, undefined);
  }
});

test("旧版 SSH 客户端只导出完整回合，保留多字节标题与线程 ID", async () => {
  for (const itemsView of ["full", "partial"]) {
    const result = await run(false, (method, params) => {
      assert.equal(method, "thread/read");
      assert.equal(params.includeTurns, true);
      return { thread: { id: ref.session_id, name: "🚲".repeat(100), turns: [{ itemsView, items: [assistant] }] } };
    });
    if (itemsView === "partial") assert.equal(result.status, "failed");
    else {
      assert.equal(result.status, "exported");
      assert.ok(Buffer.byteLength(result.filename) <= 255);
      assert.match(result.filename, /^🚲+-thread-1\.md$/u);
    }
  }
});
