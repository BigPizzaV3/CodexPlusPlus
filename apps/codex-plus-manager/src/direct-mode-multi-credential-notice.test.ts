import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const relayEditor = readFileSync(new URL("./RelayEditor.tsx", import.meta.url), "utf8");
const credentialsDialog = readFileSync(new URL("./ProviderCredentialsDialog.tsx", import.meta.url), "utf8");
const credentialsHost = readFileSync(new URL("./ProviderCredentialsHost.tsx", import.meta.url), "utf8");
const enDict = readFileSync(new URL("./i18n-en.ts", import.meta.url), "utf8");
const twDict = readFileSync(new URL("./i18n-zh-tw.ts", import.meta.url), "utf8");

test("直连模式编辑多 Key 时清晰提示自动切换仅在聚合模式生效", () => {
  const key = "多账号与多 Key 自动切换/轮换仅在聚合模式生效，直连模式只使用当前选中的单个 Key。";
  assert.ok(relayEditor.includes(`t("${key}")`), "RelayEditor 应展示直连多 Key 说明");
  assert.ok(enDict.includes(`"${key}"`), "i18n-en.ts 应包含对应英文词条");
  assert.ok(twDict.includes(`"${key}"`), "i18n-zh-tw.ts 应包含对应繁体词条");
});

test("Codex 直连模式打开账号与分配弹窗时提示多账号自动切换仅在聚合模式生效", () => {
  const accountKey = "Codex 当前为直连模式：多账号自动切换与轮换仅在聚合模式生效，直连模式只使用当前选中的单个账号。";
  const keyNotice = "Codex 当前为直连模式：多 Key 自动切换与轮换仅在聚合模式生效，直连模式只使用当前选中的单个 Key。";
  assert.ok(credentialsHost.includes("codexDirectMode"), "ProviderCredentialsHost 应根据 Codex 绑定状态识别直连模式");
  assert.ok(credentialsHost.includes(`t("${accountKey}")`));
  assert.ok(credentialsHost.includes(`t("${keyNotice}")`));
  assert.ok(credentialsDialog.includes("directModeNotice"));
  assert.ok(credentialsDialog.includes("pcd-direct-note"));
  assert.ok(enDict.includes(`"${accountKey}"`));
  assert.ok(enDict.includes(`"${keyNotice}"`));
  assert.ok(twDict.includes(`"${accountKey}"`));
  assert.ok(twDict.includes(`"${keyNotice}"`));
});
