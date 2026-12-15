import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { localResourceChoices } from "./CloudSyncPanel.resources.ts";
import { addChatLink, currentChatHistory, indexChatHistory, replaceChatHistory } from "./chatgpt-history.ts";

const panel = readFileSync(new URL("./CloudSyncPanel.tsx", import.meta.url), "utf8");

test("本地按标题筛选，仅选中的会话 ID 可进入上传队列，导入保留原有标题与归档标记", () => {
  const rows = indexChatHistory([
    { conversation_id: "another-1234", title: "其他会话" },
    { conversation_id: "example-5678", title: "仅本机可见", mapping: { text: "消息正文" }, is_archived: true },
  ]);
  const candidates = localResourceChoices([], rows, "本机", []);
  assert.deepEqual(candidates, [{ label: "ChatGPT · example-5678", link: "https://chatgpt.com/c/example-5678" }]);
  assert.deepEqual(localResourceChoices([], rows, "本机", candidates), []);
  assert.deepEqual(localResourceChoices([], [{ ...rows[0], id: "abc-1234?secret=1" }], "", []), []);
  replaceChatHistory(rows);
  try {
    assert.ok(addChatLink(candidates[0].link));
    assert.deepEqual(currentChatHistory(), rows);
  } finally {
    replaceChatHistory([]);
  }
});

test("仓库候选按来源筛选、限量、去重，不传本地元数据", () => {
  const skill = { label: "Skill · lint · demo/repo@main", link: "codexplusplus://v1/import/skill?repo=demo/repo&id=lint", path: "/local/private" };
  const other = { label: "Skill · other", link: "codexplusplus://v1/import/skill?repo=demo/other" };
  assert.deepEqual(localResourceChoices([skill, skill, other], [], "DEMO", []), [{ label: skill.label, link: skill.link }]);
  assert.deepEqual(localResourceChoices([skill, other], [], "", [skill], 1), [other]);
  assert.equal(localResourceChoices([skill, other], [], "", [], 1).length, 1);
});

test("上传经主动确认且绑定界面摘要，读取资源不走配置恢复或导入", () => {
  const push = panel.slice(panel.indexOf("const push ="), panel.indexOf("const pull ="));
  assert.match(push, /await appConfirm[\s\S]+if \(!confirmed\) return;[\s\S]+action: "push"[\s\S]+replaceSha256: draft.lastRemoteSha256/);
  assert.match(push, /resourceLinks: outgoing.map\(item => item.link\)[\s\S]+setOutgoing\(\[\]\)/);
  assert.doesNotMatch(push, /currentChatHistory|setIncoming|listSkillResources/);
  const read = panel.slice(panel.indexOf("if (onlyResources)"), panel.indexOf("const includedParts"));
  assert.match(read, /if \(!confirmed\) return;[\s\S]+action: "readResources"[\s\S]+previewSha256: preview.remoteSha256[\s\S]+setIncoming\(res.resources\)/);
  assert.doesNotMatch(read, /applyServerState|setOutgoing|addChatLink|previewResource|action: "pull"/);
  assert.match(panel, /onClick=\{\(\) => void pull\(true\)\}/);
});
