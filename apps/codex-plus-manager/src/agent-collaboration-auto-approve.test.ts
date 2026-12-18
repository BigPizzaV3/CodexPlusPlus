import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  autoApproveBaselineIds,
  nextAutoApproveTask,
  type AutoApproveTask,
} from "./agent-collaboration-auto-approve.ts";
import { EN_PLAIN, EN_TEMPLATE } from "./i18n-en.ts";

const task = (id: string, status: string, createdAtMs: number): AutoApproveTask => ({ id, status, createdAtMs });
const read = (name: string) => readFileSync(new URL(name, import.meta.url), "utf8");

test("开启自动批准时，已有待审批任务保持手动处理", () => {
  const tasks = [
    task("old-a", "awaiting_approval", 20),
    task("old-b", "awaiting_approval", 30),
    task("done", "completed", 10),
  ];
  const ignored = autoApproveBaselineIds(tasks);
  assert.deepEqual([...ignored], ["old-a", "old-b"]);
  assert.equal(nextAutoApproveTask(tasks, ignored), null);
});

test("只挑选开启后新到的最早待审批任务，顺序稳定", () => {
  const tasks = [
    task("old", "awaiting_approval", 1),
    task("running", "running", 2),
    task("new-b", "awaiting_approval", 30),
    task("new-a", "awaiting_approval", 20),
    task("new-tie-b", "awaiting_approval", 20),
  ];
  const ignored = new Set(["old"]);
  assert.equal(nextAutoApproveTask(tasks, ignored), "new-a");
  ignored.add("new-a");
  assert.equal(nextAutoApproveTask(tasks, ignored), "new-tie-b");
  ignored.add("new-tie-b");
  assert.equal(nextAutoApproveTask(tasks, ignored), "new-b");
});

test("处理失败的 ID 留在忽略集，不自动反复提交", () => {
  const tasks = [task("failed-approval", "awaiting_approval", 10)];
  const ignored = new Set(["failed-approval"]);
  assert.equal(nextAutoApproveTask(tasks, ignored), null);
});

test("页面开关默认关闭且不持久化，只通过既有 approve 动作批准", () => {
  const page = read("./AgentCollaborationPage.tsx");
  assert.match(page, /const \[autoApprove, setAutoApprove\] = useState\(false\);/);
  assert.match(page, /autoApproveIgnored\.current = autoApproveBaselineIds\(tasks\);/);
  assert.match(page, /nextAutoApproveTask\(snapshot\.tasks, autoApproveIgnored\.current\)/);
  assert.match(page, /mutate\("approve", \{ id \}/);
  assert.doesNotMatch(page, /(?:localStorage|sessionStorage)[\s\S]{0,120}autoApprove|autoApprove[\s\S]{0,120}(?:localStorage|sessionStorage)/i);
});

test("自动批准相关中英文文案齐全", () => {
  for (const key of [
    "自动批准后续任务",
    "仅本页有效",
    "默认关闭；仅本次打开页面期间有效。开启后，新到达的待批准任务会直接启动，已有待批准任务仍需手动处理。",
    "适用于所有客户端提交的委派任务。自动批准会跳过逐条检查，任务可能修改文件并消耗模型额度；关闭或离开本页后立即失效。",
    "已开启自动批准后续任务；仅本次打开页面期间有效，已有待批准任务仍需手动处理。",
    "已关闭自动批准。",
    "已自动批准任务，正在排队启动。",
    "自动批准已开启，每 2 秒检查新任务。",
  ]) {
    assert.ok(EN_PLAIN[key], `缺少英文文案：${key}`);
  }
  assert.equal(EN_TEMPLATE["自动批准后续任务"], undefined);
});
