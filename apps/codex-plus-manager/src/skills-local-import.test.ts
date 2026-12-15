import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { action, find, gatewayUI } from "./gateway-ui.test-helper.ts";

test("本地导入：取消不写入，失败留在发现页，成功后才切到已安装", async () => {
  const calls: unknown[] = [];
  const notices: string[] = [];
  let picked: string | null = null;
  let status = "failed";
  const ui = gatewayUI(async (command, args) => {
    calls.push([command, args]);
    return { status, message: status === "ok" ? "导入成功" : "缺少 SKILL.md" };
  }, { pickDirectory: async options => {
    assert.partialDeepStrictEqual(options, { directory: true, multiple: false });
    return picked;
  } });
  const render = ui.mount(ui.SkillsPage, {
    managementAgents: [], connected: [], onManagementAgentsChange: () => assert.fail("导入不应修改 Agent 配置"),
    notify: async (_title: string, message: string) => { notices.push(message); },
  });
  const tabs = () => find(render(), p => p.label === "Skills").props;
  const importFolder = async () => {
    action(render(), "从本地目录导入").onClick();
    await new Promise(resolve => setImmediate(resolve));
  };
  tabs().onChange("discover");
  await importFolder();
  assert.deepEqual(calls, []);
  assert.deepEqual(notices, []);
  picked = "/fixture/skills";
  await importFolder();
  assert.deepEqual(calls, [["import_local_skills", { path: picked }]]);
  assert.equal(tabs().value, "discover");
  assert.deepEqual(notices, ["缺少 SKILL.md"]);
  status = "ok";
  await importFolder();
  assert.equal(tabs().value, "installed");
  assert.deepEqual(notices, ["缺少 SKILL.md", "导入成功"]);
  const handlers = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");
  assert.ok(handlers.includes("commands::import_local_skills,"));
});

test("本地 Skill 不生成 GitHub 链接，仓库来源保留分支和子目录", () => {
  const { repoUrl, sourceLabel } = gatewayUI();
  const local = { repoKey: "local", repoPath: "/private/skill" };
  assert.equal(sourceLabel(local), "本地导入");
  assert.equal(repoUrl(local), "");
  assert.equal(repoUrl({ ...local, repoKey: "cc-switch" }), "");
  assert.equal(repoUrl({ repoKey: "demo/repo@dev", repoPath: "skills/check" }), "https://github.com/demo/repo/tree/dev/skills/check");
});
