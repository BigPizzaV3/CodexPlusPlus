import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

test("Manager 保存供应商各编辑页时在阻塞线程池执行写入", () => {
  const commands = readFileSync(new URL("../src-tauri/src/gateway_commands.rs", import.meta.url), "utf8");
  for (const command of [
    "update_gateway_provider",
    "save_gateway_provider_models",
    "save_gateway_provider_windows",
    "save_gateway_provider_extras",
    "save_gateway_provider_metadata",
    "apply_gateway_provider_models_sync",
    "apply_gateway_provider_windows_sync",
    "apply_gateway_provider_reasoning_sync",
  ]) {
    assert.match(commands, new RegExp(`pub async fn ${command}\\([^]*?\\{\\s*run_provider_save\\(`));
  }
  assert.match(commands, /async fn run_provider_save\([^]*?spawn_blocking\(save\)\.await/);
});

const read = (name: string) => readFileSync(new URL(`./${name}`, import.meta.url), "utf8");

test("模型列表可以手动编辑、从上游同步，后台发现的差异直接带进弹窗；「+N 新模型」和「从上游同步」打开同一个弹窗", () => {
  const dialog = read("ProviderModelsDialog.tsx");
  assert.match(dialog, /const added = entry\.upstreamNew \?\? \[\];/);
  assert.match(dialog, /if \(syncOnOpen\) void load\(\);/);
  const providers = read("GatewayProviders.tsx");
  assert.match(providers, /"save_gateway_provider_models", \{ id: entry\.id, models, defaultModel \}/);
  assert.match(providers, /onClick=\{\(\) => setModelsOpen\("edit"\)\}/);
  // 「+N 新模型」和详情里的「从上游同步」都打开模型弹窗并立刻拉上游（#2785）；没有单独的同步弹窗了。
  assert.equal(providers.match(/onClick=\{\(\) => setModelsOpen\("sync"\)\}/g)?.length, 2);
  assert.doesNotMatch(providers, /ProviderSyncDialog/);
  // 勾选的同步改动先按同步写（清掉被删模型的价格、窗口、思考等级），再写最终列表。
  assert.match(providers, /"apply_gateway_provider_models_sync", \{ id: entry\.id, remove: sync\.remove, add: sync\.add \}, t\("从上游同步"\), true\)/);
  assert.match(providers, /\{t\("从上游同步"\)\}/);
  assert.doesNotMatch(providers, /fetch_gateway_provider_models/);
  assert.doesNotMatch(providers, /只属于网关，直连模式里看不到/);
});

test("共享供应商顶栏的搜索框和按钮同高、不带按钮自己的上边距", () => {
  assert.match(read("GatewayPage.css"), /\.shell \.gw-provider-search-row \.gw-primary-button \{\s*margin-top: 0;/);
});

test("Agent 接入的开关在模型下拉之后", () => {
  const agents = read("GatewayAgents.tsx");
  const row = agents.slice(agents.indexOf('className="gw-agent-row cx-row"'));
  assert.ok(row.indexOf("<ModelPicker") < row.indexOf("<Switch"));
});
