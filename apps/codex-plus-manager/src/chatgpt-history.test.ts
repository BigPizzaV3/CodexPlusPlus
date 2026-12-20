import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { addChatLink, addChatLinks, chatHistoryScope, chatHistorySnapshot, chatIdFromLink, currentChatHistory, importChatHistory, indexChatHistory, replaceChatHistory, subscribeChatHistory, switchChatHistoryScope } from "./chatgpt-history.ts";

test("ChatGPT exports keep only index fields, merge parts and order by newest activity", () => {
  const first = indexChatHistory([{ conversation_id: "abcd-1234", title: "  chat  ", update_time: 5, is_archived: true, mapping: { private: "body" } }]);
  assert.deepEqual(first, [{ id: "abcd-1234", title: "chat", updated: 5000, archived: true }]);
  const second = indexChatHistory([
    { id: "abcd-1234", title: "older", create_time: 4, mapping: {} },
    { id: "abcd-5678", title: "newer", create_time: 6, mapping: {} },
    { id: "../invalid", title: "ignored", mapping: {} },
  ], first);
  assert.deepEqual(second.map(entry => entry.title), ["newer", "chat"]);
  assert.equal(first.length, 1);
});

test("overlapping export parts retain missing metadata in either order and respect explicit changes", () => {
  const full = { conversation_id: "test-chat-1234", title: "original", is_archived: true, update_time: 15 };
  const partial = { conversation_id: full.conversation_id, update_time: 15 };
  const expected = indexChatHistory([full]);
  for (const [first, second] of [[full, partial], [partial, full]]) {
    assert.deepEqual(indexChatHistory([second], indexChatHistory([first])), expected);
  }
  const changed = indexChatHistory([{ ...partial, update_time: 16, is_archived: false }], expected);
  assert.deepEqual(changed, [{ id: full.conversation_id, title: "original", updated: 16000, archived: false }]);
  assert.equal(expected[0].archived, true);
});

test("export timestamps use valid creation time as a fallback and compare milliseconds with fractional seconds", () => {
  const rows = indexChatHistory([
    { conversation_id: "test-chat-1234", update_time: 1700000000123 },
    { conversation_id: "test-chat-5678", update_time: 1700000000.456 },
    { conversation_id: "test-chat-9999", update_time: 0, create_time: 1700000001 },
    { conversation_id: "test-chat-8888", update_time: "invalid", create_time: 1700000000 },
  ]);
  assert.deepEqual(rows.map(row => row.updated), [1700000001000, 1700000000456, 1700000000123, 1700000000000]);
});

test("direct links add only the id, preserve exported metadata and notify on changes", () => {
  const link = "https://chatgpt.com/c/test-chat-1234";
  let changes = 0;
  const unsubscribe = subscribeChatHistory(() => changes++);
  for (const invalid of [link + "?q=x", link + "#more", link + "/../other", link.replace("/c/", "/share/"), link.replace(".com", ".com.invalid")]) {
    assert.equal(chatIdFromLink(invalid), undefined);
    assert.equal(addChatLink(invalid), false);
  }
  assert.equal(addChatLink(link), true);
  assert.deepEqual(currentChatHistory(), [{ id: "test-chat-1234", title: "", updated: 0, archived: false }]);
  replaceChatHistory(indexChatHistory([{ conversation_id: "test-chat-1234", title: "original" }], currentChatHistory()));
  assert.equal(addChatLink(link), true);
  assert.equal(currentChatHistory()[0].title, "original");
  unsubscribe();
  replaceChatHistory([]);
  assert.equal(changes, 2);
});

const firstId = "01234567-89ab-4def-8123-456789abcdef";
const secondId = "01234567-89ab-4def-8123-456789abcdee";
const firstUrl = `https://chatgpt.com/c/${firstId}`;
const secondUrl = `https://chatgpt.com/c/${secondId}`;

test("pasted chat links accept plain, titled and Markdown lines, deduplicate and publish once", () => {
  replaceChatHistory([]);
  let changes = 0;
  const unsubscribe = subscribeChatHistory(() => changes++);
  try {
    const result = addChatLinks(`${firstUrl}\r\n\r\n- [Project notes](${firstUrl})\n第二个 项目\t${secondUrl}\n${secondUrl} 别名`);
    assert.deepEqual(result, { added: 2, named: 0, singleId: undefined });
    assert.deepEqual(currentChatHistory().map(row => [row.id, row.title]), [[secondId, "第二个 项目"], [firstId, "Project notes"]]);
    assert.deepEqual(addChatLinks(firstUrl), { added: 0, named: 0, singleId: firstId });
    assert.equal(changes, 1);
  } finally { unsubscribe(); replaceChatHistory([]); }
});

test("pasted titles fill only missing names and never change archived state or timestamps", () => {
  const previous = indexChatHistory([
    { conversation_id: firstId, title: "Original", is_archived: true, update_time: 1700000000.5 },
    { conversation_id: secondId, title: "", is_archived: true, update_time: 1700000000.1 },
  ]);
  replaceChatHistory(previous);
  try {
    assert.deepEqual(addChatLinks(`New title ${firstUrl}\n${secondUrl}\tMeeting notes`), { added: 0, named: 1, singleId: undefined });
    assert.deepEqual(currentChatHistory(), [previous[0], { ...previous[1], title: "Meeting notes" }]);
    assert.equal(previous[1].title, "");
  } finally { replaceChatHistory([]); }
});

test("invalid pasted origins, paths, extra links and markup reject the entire batch with a line number", () => {
  const previous = currentChatHistory();
  for (const value of [
    firstUrl.replace("https:", "http:"), firstUrl.replace(".com", ".com.example"), firstUrl.replace(".com", ".com@other.example"),
    firstUrl.replace("chatgpt", "sub.chatgpt"), firstUrl.replace("chatgpt", "chatgрt"), firstUrl.replace(".com", ".com:443"),
    firstUrl.replace("/c/", "/share/"), firstUrl + "?secret=1", firstUrl + "#fragment", firstUrl + "/../other",
    firstUrl + "%2Fchild", `[title](${firstUrl}?x=1)`, `<a href="${firstUrl}">label</a>`, `${firstUrl} ${secondUrl}`,
    `https://example.invalid ${firstUrl}`, `title ${firstUrl} more`, `[x](javascript:alert(0))`, `${"a".repeat(1025)} ${firstUrl}`,
  ]) {
    assert.deepEqual(addChatLinks(`${secondUrl}\n\n${value}`), { error: "invalid", line: 3 });
    assert.equal(currentChatHistory(), previous);
  }
  assert.deepEqual(addChatLinks(`${firstUrl}\n`.repeat(501)), { error: "limit" });
  assert.deepEqual(addChatLinks("x".repeat(256 * 1024 + 1)), { error: "limit" });
  assert.equal(currentChatHistory(), previous);
});

test("ZIP metadata and saved JSON round-trip without messages, account data or attachments", async () => {
  const source = [{ conversation_id: "chat-1234", title: "First", update_time: 1700000000.456,
    is_archived: true, mapping: { message: "secret" }, account: "private", files: ["attachment"] }];
  const initial = currentChatHistory();
  assert.equal(await importChatHistory(initial, [async () => source]), "imported");
  const rows = currentChatHistory();
  const snapshot = chatHistorySnapshot([{ ...rows[0], ...source[0] }]);
  assert.deepEqual(snapshot, [{ conversation_id: "chat-1234", title: "First", update_time: 1700000000.456, is_archived: true }]);
  assert.deepEqual(indexChatHistory(JSON.parse(JSON.stringify(snapshot))), rows);
  replaceChatHistory([]);
});

test("cancelled ZIP, malformed second part and a concurrent link leave existing entries intact", async () => {
  const initial = indexChatHistory([{ conversation_id: "keep-1234" }]);
  replaceChatHistory(initial);
  const part = async () => [{ conversation_id: "part-1234" }];
  assert.equal(await importChatHistory(initial, [async () => null]), "cancelled");
  await assert.rejects(importChatHistory(initial, [part, async () => ({})]), /invalid_export/);
  await assert.rejects(importChatHistory(initial, [async () => { throw Error("invalid zip"); }]), /invalid zip/);
  assert.equal(currentChatHistory(), initial);
  const pending = importChatHistory(initial, [part]);
  addChatLink("https://chatgpt.com/c/next-1234");
  assert.equal(await pending, "changed");
  assert.deepEqual(currentChatHistory().map(row => row.id), ["keep-1234", "next-1234"]);
  replaceChatHistory([]);
});

test("account changes clear the temporary index and invalidate pending imports even after switching back", async () => {
  const scope = (accountRef: string) => chatHistoryScope({ activeRelayId: "shared", relayProfiles: [], nativeAuthSelection: { mode: "account", accountRef } });
  switchChatHistoryScope(scope("A"));
  addChatLink("https://chatgpt.com/c/test-1234");
  const initial = currentChatHistory();
  switchChatHistoryScope(scope("A"));
  assert.equal(currentChatHistory(), initial);
  const pending = importChatHistory(initial, [async () => [{ conversation_id: "late-1234" }]]);
  switchChatHistoryScope(scope("B"));
  assert.deepEqual(currentChatHistory(), []);
  switchChatHistoryScope(scope("A"));
  assert.equal(await pending, "changed");
  assert.deepEqual(currentChatHistory(), []);
  switchChatHistoryScope("pending");
});

test("unrelated JSON and URL-like ids are rejected", () => {
  for (const data of [{}, [3, false, null], [{ id: "some-file" }], [{ conversation_id: "https://example.test" }]]) {
    assert.throws(() => indexChatHistory(data), /invalid_export/);
  }
});

test("an older part fills a missing title without overriding newer metadata or splitting Unicode characters", () => {
  const old = { conversation_id: "chat-1234", title: "a".repeat(1023) + "📚!", update_time: 10, is_archived: false };
  const fresh = { conversation_id: old.conversation_id, title: "", update_time: 20, is_archived: true };
  for (const parts of [[fresh, old], [old, fresh]]) {
    const [row] = indexChatHistory(parts);
    assert.equal(row.title, "a".repeat(1023) + "📚");
    assert.equal(row.updated, 20000);
    assert.equal(row.archived, true);
  }
});

test("manual sidebar import reads rendered native ChatGPT metadata only, even behind the manager", async () => {
  const script = readFileSync(new URL("../../../crates/codex-plus-core/assets/chatgpt-sidebar.js", import.meta.url), "utf8");
  const read = new Function("location", "document", "window", "return (" + script + ")");
  const location = { protocol: "app:", host: "-", pathname: "/index.html" };
  const window = {} as { top?: unknown };
  window.top = window;
  const item = (id: string, title: string, excluded = false, rendered = true) => ({
    getAttribute(key: string) { assert.equal(key, "data-sidebar-archive-chatgpt-id"); return id; },
    closest(selector: string) {
      for (const marker of ["data-codex-plus-ext", "data-sidebar-archive-thread-id", "aria-hidden", "[hidden]"]) {
        assert.ok(selector.includes(marker));
      }
      return excluded;
    },
    getClientRects: () => rendered ? [{}] : [],
    querySelector: () => ({ innerText: title }),
    get innerText() { throw new Error("no extra text should be read when a label exists"); },
  });
  const document = {
    visibilityState: "hidden",
    querySelectorAll(selector: string) {
      assert.equal(selector, "[data-sidebar-navigation-root] [data-sidebar-archive-chatgpt-id]");
      return [item("chat-1234", " Test\u202e \nnot a title"), item("chat-1234", "dup"), item("chat-5678", "x", true),
        item("chat-0000", "hidden", false, false), item("bad/path", "malformed")];
    },
  };
  assert.deepEqual(read(location, document, window), [{ id: "chat-1234", title: "Test" }]);
  assert.equal(read({ ...location, protocol: "https:" }, document, window), null);
  assert.equal(read(location, document, { top: window }), null);
  const initial = indexChatHistory([{ conversation_id: "chat-1234", update_time: 100, is_archived: true }]);
  replaceChatHistory(initial);
  assert.equal(await importChatHistory(initial, [async () => [{ conversation_id: "chat-1234", title: "Test" }]]), "imported");
  assert.deepEqual(currentChatHistory(), [{ id: "chat-1234", title: "Test", updated: 100000, archived: true }]);
  replaceChatHistory([]);
});

test("manual desktop import is confirmed in the main manager window and cannot accept a caller-supplied port", () => {
  const page = readFileSync(new URL("./ChatGptHistory.tsx", import.meta.url), "utf8");
  const command = readFileSync(new URL("../src-tauri/src/chatgpt_history_commands.rs", import.meta.url), "utf8");
  assert.match(page, /const readSidebar = async \(\) => \{[\s\S]*?await appConfirm[\s\S]*?if \(!confirmed \|\| currentChatHistory\(\) !== rows\) return;[\s\S]*?invoke<unknown\[\]>\("import_chatgpt_sidebar"\)/);
  assert.match(command, /import_chatgpt_sidebar\(window: tauri::WebviewWindow\)[^{]+\{\s*if window\.label\(\) != crate::MAIN_WINDOW_LABEL/);
});
