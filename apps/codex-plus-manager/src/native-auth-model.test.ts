import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { EN_PLAIN } from "./i18n-en.ts";
import { TW_PLAIN } from "./i18n-zh-tw.ts";
import { loginChoiceAvailable, loginIdentityArgs, metadataRepairAccount, nativeAuthSelection, savedAuthLabel, shouldShowCodexLoginIdentity, type NativeAuthState } from "./native-auth-model.ts";

const state: NativeAuthState = { managed: false, selection: null, actualAccountRef: "a", actualLabel: "A", accounts: [], drift: null };

test("已发现的实际登录不被自动当作用户的明确选择", () => {
  assert.equal(nativeAuthSelection(state), "");
});

test("原生无登录选择和具体账号选择明确分离", () => {
  assert.equal(nativeAuthSelection({ ...state, managed: true, selection: { mode: "none" } }), "none");
  assert.equal(nativeAuthSelection({ ...state, managed: true, selection: { mode: "account", accountRef: "a" } }), "account:a");
  assert.equal(nativeAuthSelection({ ...state, managed: true, selection: { mode: "account", accountRef: "b" } }), "account:b");
});

test("同一供应商的附加登录往返选择器时保留完整引用", () => {
  const accountRef = "pool~account-2";
  const selected = nativeAuthSelection({ ...state, managed: true, selection: { mode: "account", accountRef } });
  assert.equal(selected, `account:${accountRef}`);
  assert.deepEqual(loginIdentityArgs(selected), { kind: "account", accountRef });
});

test("解锁更多入口是纯 API 下的开关，以前选虚拟账号的用户直接对应到纯 API", () => {
  assert.equal(nativeAuthSelection({ ...state, managed: true, selection: { mode: "none" }, localLogin: true }), "none");
  assert.equal(nativeAuthSelection({ ...state, selection: null, localLogin: true }), "none");
  assert.deepEqual(loginIdentityArgs("local"), { kind: "local", accountRef: null });
  assert.deepEqual(loginIdentityArgs("none"), { kind: "none", accountRef: null });
  assert.deepEqual(loginIdentityArgs("api"), { kind: "api", accountRef: null }, "下拉里切回纯 API：解锁开关照上次的来");
  assert.deepEqual(loginIdentityArgs("account:a"), { kind: "account", accountRef: "a" });
});

test("已保存账号显示工作区以区分同名账号", () => {
  assert.equal(savedAuthLabel({ id: "a", name: "A", email: "a@example.test", workspaceId: "workspace-1", source: "gateway" }), "A · a@example.test · workspace-1");
});

test("待应用的账号随凭据、桌面登录版本或账号列表变化失效", () => {
  const account = { id: "pool", name: "Demo", email: "", workspaceId: "shared", source: "saved", accountRevision: "r1" };
  const choice = { value: "account:pool", accountRevision: "r1" };
  assert.equal(loginChoiceAvailable(choice, { ...state, accounts: [account] }), true);
  assert.deepEqual(loginIdentityArgs(choice.value, [account]), { kind: "account", accountRef: "pool", accountRevision: "r1" });
  assert.equal(loginChoiceAvailable(choice, { ...state, accounts: [{ ...account, accountRevision: "r2" }] }), false);
  assert.equal(loginChoiceAvailable(choice, state), false);
  assert.equal(loginChoiceAvailable({ value: "current:r1" }, { ...state, currentLoginRevision: "r2" }), false);
});

test("直连纯官方账号时隐藏重复的「Codex 登录身份」选择器，聚合或非官方直连时保留", () => {
  assert.equal(shouldShowCodexLoginIdentity({ relayProfilesEnabled: true, mode: "direct", activeOfficialDirect: true }), false);
  assert.equal(shouldShowCodexLoginIdentity({ relayProfilesEnabled: true, mode: "direct", activeOfficialDirect: false }), true);
  assert.equal(shouldShowCodexLoginIdentity({ relayProfilesEnabled: true, mode: "aggregate", activeOfficialDirect: true }), true);
  assert.equal(shouldShowCodexLoginIdentity({ relayProfilesEnabled: false, mode: "direct", activeOfficialDirect: true }), true);
  assert.equal(shouldShowCodexLoginIdentity({ relayProfilesEnabled: true, mode: "direct", activeOfficialDirect: true, localLoginEnabled: true }), true);

  const relayScreen = readFileSync(new URL("./RelayScreen.tsx", import.meta.url), "utf8");
  assert.match(relayScreen, /shouldShowCodexLoginIdentity\([\s\S]*?activeOfficialDirect[\s\S]*?\)\s*\?\s*\(\s*<NativeAuthControl/);

  const injectedProvider = readFileSync(new URL("../../../assets/inject/renderer-inject/43-provider-page.js", import.meta.url), "utf8");
  assert.match(injectedProvider, /showLoginIdentity\s*\?\s*renderCodexPlusLoginIdentity\(\)\s*:\s*""/);
});

test("只允许修复当前已明确选择的已保存真实身份，不能重写其他账号", () => {
  const current: NativeAuthState = {
    ...state, managed: true, metadataRepairAvailable: true,
    selection: { mode: "account", accountRef: "a" },
    accounts: [{ id: "a", name: "name", email: "", workspaceId: "", source: "saved" }],
  };
  assert.equal(metadataRepairAccount(current, false), "a");
  assert.equal(metadataRepairAccount(current, true), null);
  assert.equal(metadataRepairAccount(null, false), null);
  for (const patch of [
    { localLogin: true }, { managed: false }, { metadataRepairAvailable: false }, { accounts: [] },
    { selection: null }, { actualAccountRef: "other" }, { drift: "changed" }, { restartBlockedReason: "wsl" },
  ]) {
    assert.equal(metadataRepairAccount({ ...current, ...patch }, false), null);
  }
  const ui = readFileSync(new URL("./NativeAuthControls.tsx", import.meta.url), "utf8");
  assert.match(ui, /invoke\("repair_codex_login_metadata", \{ accountRef: repairAccount \}\)/);
  assert.match(ui, /codexAppSkipCloudSession/);
});

test("检测到当前桌面登录时仍需明确应用，提交时只带进程内版本号", () => {
  const detected = { ...state, currentLoginRevision: "2cfc44a0af120321", actualAccountRef: null };
  assert.equal(nativeAuthSelection(detected), "");
  assert.deepEqual(loginIdentityArgs("current:" + detected.currentLoginRevision), {
    kind: "current", accountRef: detected.currentLoginRevision,
  });
});

test("纯 API 供应商 auth.json 编辑区准确区分订阅凭据并引导至导入入口 (#3936)", async () => {
  const { authJsonLooksLikeChatGptSubscription } = await import("./native-auth-model.ts");
  assert.equal(authJsonLooksLikeChatGptSubscription(JSON.stringify({
    auth_mode: "chatgpt",
    tokens: { access_token: "at-1", refresh_token: "rt-1", account_id: "acct-1" },
  })), true);
  assert.equal(authJsonLooksLikeChatGptSubscription(JSON.stringify({
    id_token: "id-1",
    access_token: "at-1",
    refresh_token: "rt-1",
    account_id: "acct-1",
    email: "user@example.test",
    type: "codex",
  })), true);
  assert.equal(authJsonLooksLikeChatGptSubscription(JSON.stringify({ OPENAI_API_KEY: "sk-test" })), false);
  assert.equal(authJsonLooksLikeChatGptSubscription(JSON.stringify({
    tokens: { access_token: "at-local", refresh_token: "local-refresh", account_id: "acc-local" },
  })), false);
  assert.equal(authJsonLooksLikeChatGptSubscription("not-json"), false);

  const editor = readFileSync(new URL("./RelayEditor.tsx", import.meta.url), "utf8");
  assert.match(editor, /authJsonLooksLikeChatGptSubscription\(profile\.authContents\)/);
  assert.match(editor, /不用于导入或恢复 ChatGPT 订阅登录/);

  const nativeAuth = readFileSync(new URL("./NativeAuthControls.tsx", import.meta.url), "utf8");
  assert.match(nativeAuth, /onImportAuthJson\?: \(\) => void/);
  assert.match(nativeAuth, /t\("导入 auth\.json"\)/);
});

test("纯 API 提示精简且官方 GPT 上下文说明清楚覆盖关系，英/繁词典同步 (#3904)", () => {
  const nativeAuth = readFileSync(new URL("./NativeAuthControls.tsx", import.meta.url), "utf8");
  const pureApiHint = "已保存的账号会保留";
  assert.match(nativeAuth, /value:\s*"none",\s*label:\s*t\("纯 API"\),\s*hint:\s*t\("已保存的账号会保留"\)/);
  assert.doesNotMatch(nativeAuth, /不登录 ChatGPT，用供应商的 API Key；已保存的账号会保留/);

  const connectionMode = readFileSync(new URL("./CodexConnectionMode.tsx", import.meta.url), "utf8");
  const contextDetail = "一键批量覆盖各官方账号「编辑 → 窗口」设置（默认保留各自设置），含自动聚合，重启 Codex 生效；实际窗口上限取决于上游。";
  assert.ok(connectionMode.includes(`detail={t("${contextDetail}")}`), "官方 GPT 上下文应明确说明批量覆盖单账号窗口设置");

  for (const key of [pureApiHint, contextDetail]) {
    assert.ok(EN_PLAIN[key], `i18n-en.ts 缺少 EN_PLAIN["${key}"]`);
    assert.ok(TW_PLAIN[key], `i18n-zh-tw.ts 缺少 TW_PLAIN["${key}"]`);
  }
});
