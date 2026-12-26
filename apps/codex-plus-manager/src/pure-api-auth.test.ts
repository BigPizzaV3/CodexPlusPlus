import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import vm from "node:vm";
import ts from "typescript";
import { modelSlugFromRowName, retainModelMetadataForSlugs, suffixWindowString } from "./model-metadata.ts";
import { modelWindowRowsFromProfile, serializeModelWindowRows } from "./model-windows.ts";
import { serializeRelayHeaders } from "./relay-headers.ts";
import { setIndependentProxyConfigured, requiresLocalForwarding, normalizeRelayModelRoutes } from "./model-routes.ts";
import { sessionProviderForProtocol } from "./relay-session.ts";
import { aggregateMemberCandidates, isAggregateProfile, isOfficialLoginMemberProfile } from "./aggregate-members.ts";
import { relayProfileWithNormalizedApiKeys, relayProfileWithUpdatedApiKey } from "./provider-api-keys.ts";
import { resolveProviderName, tomlSectionStringValue } from "./provider-name.ts";
import { readAppSource } from "./app-source.test-helper.ts";
import { tomlSyntaxLines as tomlStructureMask } from "./context-config-text.ts";

// 执行 App 中实际使用的配置 helper，避免把另一份实现复制进测试。
const source = readAppSource() + "\n" + readFileSync(new URL("./relay-profile-editing.ts", import.meta.url), "utf8")
  + "\n" + readFileSync(new URL("./relay-local-proxy.ts", import.meta.url), "utf8");
const app = ts.createSourceFile("App.tsx", source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
const names = new Set([
  "withGeneratedRelayFiles", "buildRelayConfigToml", "buildRelayAuthJson", "buildOfficialRelayAuthJson",
  "deriveRelayProfileFromFiles", "applyRelayProfilePatchToFiles", "codexModelFromConfig", "parseModelSuffix",
  "codexBaseUrlFromConfig", "codexExperimentalBearerTokenFromConfig", "codexProviderStringFromConfig",
  "codexApiKeyFromAuth", "codexTopLevelIntFromConfig", "rootTomlStringValue", "tomlSectionName",
  "tomlStringAssignmentValue", "setAuthOpenAiApiKey", "setRootTomlStringKey", "setManagedOpenAiBaseUrl",
  "setRootTomlIntKey", "setRootTomlLine", "removeRootTomlKey", "setCodexProviderStringKey",
  "setCodexExperimentalBearerToken", "removeCodexExperimentalBearerToken", "ensureCodexProviderDefaults",
  "setTomlSectionBoolKey", "setTomlSectionStringKey", "setTomlSectionRawKey", "removeTomlSectionKey",
  "tomlString", "ensureTrailingNewline", "joinTomlSections", "splitTomlRootAndTables",
  "normalizeRelaySessionProvider", "relaySessionProviderFromConfig", "relaySessionProvider",
  "relayEditorMode", "relayDraftWithModelRows",
  "isAggregateRelayProfile",
  "tomlQuotedValue", "tomlDottedKeyPath", "tomlKeyPathName", "codexProviderSectionName",
  "tomlKeyAssignment", "tomlInlineComment",
]);
const helpers = app.statements.filter((node) =>
  ts.isFunctionDeclaration(node) && node.name && names.has(node.name.text));
assert.equal(helpers.length, names.size);
const code = ts.transpileModule(helpers.map((node) => node.getText(app).replace(/^export /, "")).join("\n"), {
  compilerOptions: { target: ts.ScriptTarget.ES2022, module: ts.ModuleKind.CommonJS },
}).outputText;
const context = vm.createContext({
  exports: {},
  tomlStructureMask,
  PROTOCOL_PROXY_BASE_URL: "http://127.0.0.1:57321/v1",
  CHAT_UPSTREAM_BASE_URL_KEY: "codex_plus_chat_base_url",
  requiresLocalForwarding, normalizeRelayModelRoutes, sessionProviderForProtocol, modelSlugFromRowName, suffixWindowString,
  retainModelMetadataForSlugs, serializeModelWindowRows, serializeRelayHeaders,
  aggregateMemberCandidates, isAggregateProfile, isOfficialLoginMemberProfile,
  relayProfileWithUpdatedApiKey, resolveProviderName, tomlSectionStringValue,
});
vm.runInContext(code, context);

function profile(flag?: boolean) {
  const authFlag = flag === undefined ? "" : "requires_openai_auth = " + flag + "\n";
  return {
    relayMode: "pureApi", sessionProvider: "custom", protocol: "responses", noAuth: false,
    model: "fixture-model", baseUrl: "https://relay.example/v1", upstreamBaseUrl: "https://relay.example/v1",
    apiKey: "fixture-provider-key", officialMixApiKey: false, modelRoutes: [],
    configContents: 'model_provider = "vendor"\n\n[model_providers.vendor]\nname = "Friendly vendor"\nwire_api = "responses"\nbase_url = "https://relay.example/v1"\n' + authFlag,
    authContents: JSON.stringify({ OPENAI_API_KEY: "fixture-provider-key", vendor: "stored" }),
  };
}

test("new pure API files use explicit provider auth without requiring official login", () => {
  const generated = context.withGeneratedRelayFiles(profile());
  assert.match(generated.configContents, /requires_openai_auth = false/);
  assert.match(generated.configContents, /experimental_bearer_token = "fixture-provider-key"/);
  assert.equal(JSON.parse(generated.authContents).OPENAI_API_KEY, "fixture-provider-key");
});

test("Responses 图片处理对新建、编辑和关闭后的配置使用同一转发规则", () => {
  for (const mode of ["strip", "vlm"]) {
    const source = profile();
    const modelVlm = JSON.stringify({ "another-model": mode });
    const generated = context.withGeneratedRelayFiles({ ...source, modelVlm });
    const edited = context.applyRelayProfilePatchToFiles(source, { modelVlm });
    for (const configured of [generated, edited]) {
      assert.equal(context.codexBaseUrlFromConfig(configured.configContents), context.PROTOCOL_PROXY_BASE_URL);
      assert.equal(configured.upstreamBaseUrl, source.baseUrl);
      const restored = context.applyRelayProfilePatchToFiles(configured, { modelVlm: "{}" });
      assert.equal(context.codexBaseUrlFromConfig(restored.configContents), source.baseUrl);
    }
  }
});

test("供应商编辑器仅改名保存后仍按列表外模型的图片规则转发", () => {
  for (const mode of ["strip", "vlm"]) {
    const original = context.withGeneratedRelayFiles({
      ...profile(), modelList: "other", modelMetadata: "", modelVlm: JSON.stringify({ fixture: mode }),
    });
    const rows = modelWindowRowsFromProfile(original.modelList, "{}", original.modelVlm);
    const renamed = context.applyRelayProfilePatchToFiles(original, { name: "renamed" });
    const saved = context.relayDraftWithModelRows(renamed, rows);
    assert.equal(saved.name, "renamed");
    assert.equal(saved.modelList, "other");
    assert.equal(saved.modelVlm, original.modelVlm);
    assert.equal(requiresLocalForwarding(saved), true);
    assert.equal(context.codexBaseUrlFromConfig(saved.configContents), context.PROTOCOL_PROXY_BASE_URL);
  }
});

test("independent proxy keeps generated and edited Responses configs local without losing upstream or other draft fields", () => {
  const original = { ...profile(), id: "independent-proxy-regression", userAgent: "unsaved-draft-agent" };
  setIndependentProxyConfigured(original.id, true);
  try {
    const generated = context.withGeneratedRelayFiles(original);
    assert.match(generated.configContents, /base_url = "http:\/\/127\.0\.0\.1:57321\/v1"/);
    const edited = context.applyRelayProfilePatchToFiles(original, { baseUrl: "https://edited.example/v1" });
    assert.match(edited.configContents, /base_url = "http:\/\/127\.0\.0\.1:57321\/v1"/);
    assert.equal(edited.upstreamBaseUrl, "https://edited.example/v1");
    assert.equal(edited.userAgent, original.userAgent);
    assert.equal(edited.apiKey, original.apiKey);
    setIndependentProxyConfigured(original.id, false);
    const cleared = context.applyRelayProfilePatchToFiles(edited, { baseUrl: edited.baseUrl });
    assert.match(cleared.configContents, /base_url = "https:\/\/edited\.example\/v1"/);
  } finally {
    setIndependentProxyConfigured(original.id, false);
  }
});

test("legacy false, missing, and true templates gain provider auth while preserving their settings", () => {
  for (const flag of [false, undefined, true]) {
    const normalized = context.deriveRelayProfileFromFiles(profile(flag));
    assert.match(normalized.configContents, /experimental_bearer_token = "fixture-provider-key"/);
    assert.match(normalized.configContents, /name = "Friendly vendor"/);
    assert.equal(context.rootTomlStringValue(normalized.configContents, "model_provider"), "vendor");
    if (flag === undefined) assert.doesNotMatch(normalized.configContents, /requires_openai_auth/);
    else assert.match(normalized.configContents, new RegExp("requires_openai_auth = " + flag));
  }
});

test("editing and clearing the API key keeps provider and auth snapshots consistent", () => {
  for (const flag of [false, undefined, true]) {
    const updated = context.applyRelayProfilePatchToFiles(profile(flag), { apiKey: "fixture-edited-key" });
    assert.equal(updated.apiKey, "fixture-edited-key");
    assert.match(updated.configContents, /experimental_bearer_token = "fixture-edited-key"/);
    assert.equal(JSON.parse(updated.authContents).OPENAI_API_KEY, "fixture-edited-key");
    assert.equal(JSON.parse(updated.authContents).vendor, "stored");
    const cleared = context.applyRelayProfilePatchToFiles(updated, { apiKey: "" });
    assert.doesNotMatch(cleared.configContents, /experimental_bearer_token/);
    assert.equal(JSON.parse(cleared.authContents).OPENAI_API_KEY, "");
    if (flag === undefined) assert.doesNotMatch(updated.configContents, /requires_openai_auth/);
    else assert.match(updated.configContents, new RegExp("requires_openai_auth = " + flag));
  }
});

test("auth and config editors rotate only the selected named key through save and reload", () => {
  for (const source of ["auth", "config"]) {
    const original = relayProfileWithNormalizedApiKeys(context.deriveRelayProfileFromFiles(profile(false)));
    original.apiKeys!.push({ id: "backup", name: "备用", apiKey: "fixture-backup-key" });
    const edited = context.deriveRelayProfileFromFiles({
      ...original,
      ...(source === "auth"
        ? { authContents: JSON.stringify({ OPENAI_API_KEY: "fixture-rotated-key", vendor: "stored" }) }
        : { configContents: original.configContents.replace("fixture-provider-key", "fixture-rotated-key") }),
    }, source);
    const saved = relayProfileWithNormalizedApiKeys(edited);
    const reloaded = context.deriveRelayProfileFromFiles(JSON.parse(JSON.stringify(saved)));
    assert.equal(reloaded.apiKey, "fixture-rotated-key");
    assert.equal(reloaded.activeApiKeyId, original.activeApiKeyId);
    assert.equal(reloaded.apiKeys[0].apiKey, "fixture-rotated-key");
    assert.equal(reloaded.apiKeys[1].apiKey, "fixture-backup-key");
    assert.equal(JSON.parse(reloaded.authContents).OPENAI_API_KEY, "fixture-rotated-key");
    assert.equal(JSON.parse(reloaded.authContents).vendor, "stored");
    assert.equal(context.codexExperimentalBearerTokenFromConfig(reloaded.configContents), "fixture-rotated-key");
    assert.equal(original.apiKeys![0].apiKey, "fixture-provider-key");
  }
});

test("file editors can clear the selected key without restoring a backup", () => {
  for (const source of ["auth", "config"]) {
    const original = relayProfileWithNormalizedApiKeys(context.deriveRelayProfileFromFiles(profile(false)));
    original.apiKeys!.push({ id: "backup", name: "备用", apiKey: "fixture-backup-key" });
    const cleared = context.deriveRelayProfileFromFiles({
      ...original,
      ...(source === "auth"
        ? { authContents: JSON.stringify({ OPENAI_API_KEY: "", vendor: "stored" }) }
        : { configContents: context.removeCodexExperimentalBearerToken(original.configContents) }),
    }, source);
    assert.equal(relayProfileWithNormalizedApiKeys(cleared).apiKey, "");
    assert.equal(cleared.apiKeys[0].apiKey, "");
    assert.equal(cleared.apiKeys[1].apiKey, "fixture-backup-key");
    assert.equal(context.codexExperimentalBearerTokenFromConfig(cleared.configContents), "");
    assert.equal(JSON.parse(cleared.authContents).OPENAI_API_KEY, "");
  }
});

test("file editor callbacks keep rotated credentials through profile normalization", () => {
  const editors = app.statements.find((node) => ts.isFunctionDeclaration(node) && node.name?.text === "RelayFileEditors")!;
  const handlers = new Map<string, string>();
  const visit = (node: ts.Node) => {
    if (ts.isJsxAttribute(node) && node.name.getText(app).replace(/^export /, "") === "onValueChange"
      && node.initializer && ts.isJsxExpression(node.initializer)) {
      const value = node.parent.properties.find((attr) => ts.isJsxAttribute(attr) && attr.name.getText(app).replace(/^export /, "") === "value");
      if (value && ts.isJsxAttribute(value) && value.initializer && ts.isJsxExpression(value.initializer)) {
        handlers.set(value.initializer.expression!.getText(app).replace(/^export /, ""), node.initializer.expression!.getText(app).replace(/^export /, ""));
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(editors);
  for (const field of ["configPreview", "profile.authContents"]) {
    const original = relayProfileWithNormalizedApiKeys(context.deriveRelayProfileFromFiles(profile(false)));
    let edited: typeof original | undefined;
    const compiled = ts.transpileModule(`const handler = ${handlers.get(field)};`, {
      compilerOptions: { target: ts.ScriptTarget.ES2022 },
    }).outputText;
    const handler = new Function("profile", "onProfileChange", "deriveRelayProfileFromFiles",
      "stripCommonConfigTextFallback", "relayCombinedCommonConfig", "stripContextEntriesFromConfig", "entries", "form",
      `${compiled}; return handler;`)(original, (value: typeof original) => { edited = value; },
        context.deriveRelayProfileFromFiles, (value: string) => value, () => "", (value: string) => value, {}, {});
    handler(field === "configPreview"
      ? original.configContents.replace("fixture-provider-key", "fixture-rotated-key")
      : original.authContents.replace("fixture-provider-key", "fixture-rotated-key"));
    assert.ok(edited);
    assert.equal(relayProfileWithNormalizedApiKeys(edited).apiKey, "fixture-rotated-key");
  }
});

test("unfinished auth edits retain the text and the selected credential", () => {
  const original = relayProfileWithNormalizedApiKeys(context.deriveRelayProfileFromFiles(profile(false)));
  const authContents = '{"OPENAI_API_KEY": "unfinished';
  const edited = context.deriveRelayProfileFromFiles({ ...original, authContents }, "auth");
  assert.equal(edited.authContents, authContents);
  assert.equal(edited.apiKeys[0].apiKey, "fixture-provider-key");
});

test("mixed API config rotation preserves OAuth and the selected named key", () => {
  const original = relayProfileWithNormalizedApiKeys(context.withGeneratedRelayFiles({
    ...profile(), relayMode: "official", officialMixApiKey: true,
    authContents: JSON.stringify({ tokens: { access_token: "fixture-oauth" } }),
  }));
  const edited = context.deriveRelayProfileFromFiles({
    ...original, configContents: original.configContents.replace("fixture-provider-key", "fixture-rotated-key"),
  }, "config");
  assert.equal(relayProfileWithNormalizedApiKeys(edited).apiKey, "fixture-rotated-key");
  assert.equal(JSON.parse(edited.authContents).tokens.access_token, "fixture-oauth");
  assert.equal(JSON.parse(edited.authContents).OPENAI_API_KEY, undefined);
});

test("inline imports and backfilled auth snapshots keep explicit provider credentials", () => {
  const imported = profile(false);
  imported.authContents = "{}";
  imported.configContents += 'experimental_bearer_token = "fixture-import-key"\n';
  const normalized = context.deriveRelayProfileFromFiles(imported);
  assert.equal(normalized.apiKey, "fixture-import-key");
  assert.match(normalized.configContents, /experimental_bearer_token = "fixture-import-key"/);
  const backfilled = context.deriveRelayProfileFromFiles(profile(false));
  assert.match(backfilled.configContents, /experimental_bearer_token = "fixture-provider-key"/);
  assert.equal(JSON.parse(backfilled.authContents).vendor, "stored");
});

test("protocol and model-route edits retain explicit auth for local transport", () => {
  for (const patch of [
    { protocol: "chatCompletions" },
    { modelRoutes: [{ model: "fixture-model", targetRelayId: "other", targetModel: "upstream" }] },
  ]) {
    const updated = context.applyRelayProfilePatchToFiles(profile(false), patch);
    assert.match(updated.configContents, /base_url = "http:\/\/127\.0\.0\.1:57321\/v1"/);
    assert.match(updated.configContents, /experimental_bearer_token = "fixture-provider-key"/);
    assert.match(updated.configContents, /requires_openai_auth = false/);
  }
});

test("no-auth snapshots do not expose a real provider bearer", () => {
  const noAuth = { ...profile(), noAuth: true };
  noAuth.configContents += 'experimental_bearer_token = "fixture-provider-key"\n';
  assert.doesNotMatch(context.deriveRelayProfileFromFiles(noAuth).configContents, /experimental_bearer_token/);
  assert.doesNotMatch(context.withGeneratedRelayFiles(noAuth).configContents, /experimental_bearer_token/);
});

test("official mixed API still uses explicit provider auth while preserving OAuth", () => {
  const mixed = {
    ...profile(), relayMode: "official", officialMixApiKey: true,
    authContents: JSON.stringify({ auth_mode: "chatgpt", tokens: { access_token: "fixture-oauth" } }),
  };
  const generated = context.withGeneratedRelayFiles(mixed);
  assert.match(generated.configContents, /requires_openai_auth = true/);
  assert.match(generated.configContents, /experimental_bearer_token = "fixture-provider-key"/);
  assert.equal(JSON.parse(generated.authContents).tokens.access_token, "fixture-oauth");
  assert.doesNotMatch(generated.configContents, /fixture-oauth/);
});

test("provider editor exposes official, mixed API, and pure API as one mode choice", () => {
  assert.equal(context.relayEditorMode({ relayMode: "official", officialMixApiKey: false }), "official");
  assert.equal(context.relayEditorMode({ relayMode: "official", officialMixApiKey: true }), "mixedApi");
  assert.equal(context.relayEditorMode({ relayMode: "mixedApi", officialMixApiKey: false }), "mixedApi");
  assert.equal(context.relayEditorMode({ relayMode: "pureApi", officialMixApiKey: false }), "pureApi");
});

const tableCases = [
  { id: "vendor", header: '[model_providers."vendor"] # keep-header' },
  { id: "vendor", header: "[model_providers.'vendor'] # keep-header" },
  { id: "vendor", header: "[ model_providers . vendor ] # keep-header" },
  { id: "vendor", header: '[ "model_providers" . "\\u0076endor" ] # keep-header' },
  { id: "vendor.one", header: '[model_providers."vendor.one"] # keep-header' },
  { id: 'vendor"quote', header: '[model_providers."vendor\\"quote"] # keep-header' },
  { id: "vendor\\path", header: "[model_providers.'vendor\\path'] # keep-header" },
  { id: "vendor]hash#", header: '[model_providers."vendor]hash#"] # keep-header' },
  { id: "vendor🐋", header: '[model_providers."vendor\\U0001F40B"] # keep-header' },
];

// 同一份输出也供独立 Rust TOML parser 验证，测试不依赖额外的 JS TOML 库。
export const authRoundTripFixtures = tableCases.map(({ id, header }) => {
  const original = {
    ...profile(false),
    configContents: '"model_provider" = ' + JSON.stringify(id) + ' # keep-root\n\n' + header
      + '\nname = "Friendly vendor"\nwire_api = "responses"\nbase_url = "https://relay.example/v1"\nrequires_openai_auth = false\n'
      + "'experimental_bearer_token' = \"fixture-old-key\" # keep-token\n",
  };
  const loaded = context.deriveRelayProfileFromFiles(original);
  const edited = context.applyRelayProfilePatchToFiles(loaded, { apiKey: "fixture-edited-key" });
  const reloaded = context.deriveRelayProfileFromFiles(edited);
  return { id, header, loaded: loaded.configContents, edited: edited.configContents, reloaded: reloaded.configContents };
});

test("quoted and dotted provider headers survive loading, editing, and saving without duplicate tables", () => {
  for (const fixture of authRoundTripFixtures) {
    const section = context.codexProviderSectionName(fixture.id);
    for (const config of [fixture.loaded, fixture.edited, fixture.reloaded]) {
      assert.ok(config.includes(fixture.header), fixture.header);
      assert.ok(config.includes("# keep-root"));
      assert.ok(config.includes("# keep-token"));
      assert.match(config, /name = "Friendly vendor"/);
      assert.equal(context.rootTomlStringValue(config, "model_provider"), fixture.id);
      assert.equal(config.split("\n").filter((line: string) => context.tomlSectionName(line) === section).length, 1);
    }
    assert.equal(context.codexExperimentalBearerTokenFromConfig(fixture.reloaded), "fixture-edited-key");
    assert.equal(fixture.edited, fixture.reloaded);
  }
});

test("a dotted provider id is distinct from a nested inactive provider table", () => {
  const input = {
    ...profile(false),
    configContents: 'model_provider = "vendor.one"\n\n[model_providers.vendor.one]\nexperimental_bearer_token = "fixture-inactive-key"\n\n[model_providers."vendor.one"]\nbase_url = "https://active.example/v1"\n',
  };
  const loaded = context.deriveRelayProfileFromFiles(input);
  assert.equal(context.codexExperimentalBearerTokenFromConfig(loaded.configContents), "fixture-provider-key");
  assert.equal(context.tomlSectionName("[model_providers.vendor.one]"), "model_providers.vendor.one");
  assert.equal(context.tomlSectionName('[model_providers."vendor.one"]'), 'model_providers."vendor.one"');
  assert.equal(loaded.configContents.split('experimental_bearer_token = "fixture-inactive-key"').length - 1, 1);
});

test("missing active credentials never borrow an inactive provider key or OAuth token", () => {
  const config = 'model_provider = "vendor"\n\n[model_providers."vendor"]\nbase_url = "https://active.example/v1"\n\n[model_providers.other]\nexperimental_bearer_token = "fixture-inactive-key"\n';
  for (const authContents of ["{}", JSON.stringify({ tokens: { access_token: "fixture-oauth" } })]) {
    const loaded = context.deriveRelayProfileFromFiles({ ...profile(false), authContents, configContents: config });
    assert.equal(loaded.apiKey, "");
    assert.equal(loaded.configContents, config);
    assert.equal(context.codexExperimentalBearerTokenFromConfig(config), "");
  }
  const own = context.deriveRelayProfileFromFiles({ ...profile(false), configContents: config });
  assert.equal(context.codexExperimentalBearerTokenFromConfig(own.configContents), "fixture-provider-key");
  assert.equal(own.configContents.split("fixture-inactive-key").length - 1, 1);
});

test("custom transport fallback requires an explicit managed OpenAI endpoint", () => {
  const transport = '\n[model_providers."custom"]\nexperimental_bearer_token = "fixture-transport-key"\n';
  assert.equal(context.codexExperimentalBearerTokenFromConfig('model_provider = "openai"\n' + transport), "");
  assert.equal(context.codexExperimentalBearerTokenFromConfig('model_provider = "openai"\nopenai_base_url = "http://127.0.0.1:57321/v1"\n' + transport), "fixture-transport-key");
});

test("array tables end the provider scope instead of receiving its new token", () => {
  const input = {
    ...profile(false),
    configContents: 'model_provider = "vendor"\n\n[model_providers."vendor"] # keep-header\nbase_url = "https://active.example/v1"\n\n[[extras]]\nname = "unchanged"\n',
  };
  const loaded = context.deriveRelayProfileFromFiles(input);
  assert.equal(context.codexExperimentalBearerTokenFromConfig(loaded.configContents), "fixture-provider-key");
  assert.ok(loaded.configContents.indexOf("experimental_bearer_token") < loaded.configContents.indexOf("[[extras]]"));
  assert.ok(loaded.configContents.endsWith('[[extras]]\nname = "unchanged"\n'));
});

const promptBlocks = [
  'developer_instructions = """\n[model_providers.custom]\nbase_url = "https://example.invalid"\nexperimental_bearer_token = "prompt-text-not-a-credential"\n# ] and escaped quotes: \\"\\\"\\\"\n"""\n',
  "developer_instructions = '''\n[model_providers.custom]\nbase_url = \"https://example.invalid\"\nexperimental_bearer_token = 'prompt-text-not-a-credential'\n# ] and double quotes: \"\"\"\n'''\n",
];
export const authPromptFixtures = promptBlocks.map((promptBlock) => {
  const original = '# Outside comment with """ and ]\n' + promptBlock
    + 'model_provider = "vendor"\n\n[model_providers.vendor]\nbase_url = "https://relay.example/v1"\n';
  const loaded = context.deriveRelayProfileFromFiles({ ...profile(false), configContents: original });
  const edited = context.applyRelayProfilePatchToFiles(loaded, { apiKey: "fixture-edited-key" });
  const reloaded = context.deriveRelayProfileFromFiles(edited);
  return { original, promptBlock, loaded: loaded.configContents, edited: edited.configContents, reloaded: reloaded.configContents };
});

test("multiline prompt text never receives provider credentials or supplies fake TOML structure", () => {
  for (const fixture of authPromptFixtures) {
    for (const config of [fixture.loaded, fixture.edited, fixture.reloaded]) {
      assert.equal(context.rootTomlStringValue(config, "model_provider"), "vendor");
      assert.ok(config.includes(fixture.promptBlock), "prompt source must remain byte-for-byte unchanged");
    }
    assert.equal(context.codexExperimentalBearerTokenFromConfig(fixture.loaded), "fixture-provider-key");
    assert.equal(context.codexExperimentalBearerTokenFromConfig(fixture.reloaded), "fixture-edited-key");
  }
});

// issue #2682：改 Base URL 等字段时会走 ensureCodexProviderDefaults，
// 它必须保留用户已写的 name，只在缺失/空白时回落到 provider id。
test("editing other provider fields keeps a customized provider name", () => {
  const original = [
    'model_provider = "custom"',
    '',
    '[model_providers.custom]',
    'name = "My relay"',
    'wire_api = "responses"',
    'base_url = "https://relay.example.invalid/v1"',
    '',
  ].join('\n');

  const edited = context.setCodexProviderStringKey(original, 'base_url', 'https://relay2.example.invalid/v1');

  assert.equal(context.tomlSectionStringValue(edited, 'model_providers.custom', 'name'), 'My relay');
  assert.match(edited, /base_url = "https:\/\/relay2\.example\.invalid\/v1"/);
});

test("provider defaults still fill the name when it is missing or blank", () => {
  const missing = 'model_provider = "custom"\n\n[model_providers.custom]\nwire_api = "responses"\n';
  assert.equal(
    context.tomlSectionStringValue(context.ensureCodexProviderDefaults(missing, 'custom'), 'model_providers.custom', 'name'),
    'custom',
  );

  const blank = 'model_provider = "custom"\n\n[model_providers.custom]\nname = "   "\nwire_api = "responses"\n';
  assert.equal(
    context.tomlSectionStringValue(context.ensureCodexProviderDefaults(blank, 'custom'), 'model_providers.custom', 'name'),
    'custom',
  );
});
