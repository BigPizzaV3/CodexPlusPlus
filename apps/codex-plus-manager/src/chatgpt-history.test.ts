import assert from "node:assert/strict";
import test from "node:test";
import { addChatLink, chatIdFromLink, currentChatHistory, indexChatHistory, replaceChatHistory, subscribeChatHistory } from "./chatgpt-history.ts";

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

test("unrelated JSON and URL-like ids are rejected", () => {
  for (const data of [{}, [3, false, null], [{ id: "some-file" }], [{ conversation_id: "https://example.test" }]]) {
    assert.throws(() => indexChatHistory(data), /invalid_export/);
  }
});
