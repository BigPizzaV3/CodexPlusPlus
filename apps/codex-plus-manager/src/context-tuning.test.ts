import assert from "node:assert/strict";
import { it } from "node:test";
import { readFile } from "node:fs/promises";

/**
 * 内置拓展「上下文与子代理」。
 *
 * 钉死：
 *   1. config/read 的生效值（include_* 默认 true）→ 「没设置」用 null 表示；
 *   2. 草稿校验范围，超范围不写（batchWrite 不查范围，写进去 Codex 就拒载）；
 *   3. 只写改过的键，删除用 replace + null；
 *   4. 回读不一致或读不了时只能从本次写入的版本恢复；
 *   5. 四处登记一致；
 *   6. 子代理并发数按「不含主代理」显示和保存，v2 表里手写过的数值跟着改，没写过时绝不新建。
 */

const SHARD_URL = new URL("../../../assets/inject/renderer-inject/96-context-tuning.js", import.meta.url);

type Values = Record<string, unknown>;
type Edit = { key: string; value: unknown };
type Snapshot = { config: Values; userConfig: Values; version: string; filePath: string | null };

async function runtime() {
  const source = await readFile(SHARD_URL, "utf8");
  return new Function(
    `${source}\nreturn {
      fields: codexPlusContextTuningFields,
      fromConfig: codexPlusContextTuningValuesFromConfig,
      draftFrom: codexPlusContextTuningDraftFromValues,
      parse: codexPlusContextTuningParseDraft,
      edits: codexPlusContextTuningEdits,
      batch: codexPlusContextTuningBatchEdits,
      read: codexPlusContextTuningConfigRead,
      apply: codexPlusContextTuningApply,
      templates: codexPlusContextTuningTemplates,
    };`,
  )() as {
    fields: Array<{ key: string; kind: string }>;
    fromConfig(config: unknown): Values;
    draftFrom(values: Values): Values;
    parse(draft: Values): { values: Values; errors: Record<string, string> };
    edits(loaded: Values, values: Values): Edit[];
    batch(edits: Edit[]): Array<{ keyPath: string; value: unknown; mergeStrategy: string }>;
    read(client: unknown): Promise<Snapshot>;
    apply(client: unknown, edits: Edit[], previous: Snapshot): Promise<Snapshot>;
    templates: Array<{ id: string; text: string }>;
  };
}

const defaults = {
  compact_prompt: null,
  model_post_turn_compact_threshold_percent: null,
  tool_output_token_limit: null,
  include_environment_context: true,
  include_environment_context_time: true,
  include_permissions_instructions: true,
  include_apps_instructions: true,
  include_collaboration_mode_instructions: true,
};

it("生效值里的默认 true 读成「没设置」，false 才算不发送", async () => {
  const api = await runtime();
  const values = api.fromConfig({ ...defaults, include_permissions_instructions: false, tool_output_token_limit: 200, compact_prompt: "  " });
  assert.equal(values.include_environment_context, null);
  assert.equal(values.include_permissions_instructions, false);
  assert.equal(values.tool_output_token_limit, 200);
  assert.equal(values.compact_prompt, null, "空白提示词等于没设置");
  const draft = api.draftFrom(values);
  assert.equal(draft.include_permissions_instructions, true, "勾上「不发送」");
  assert.equal(draft.include_environment_context, false);
  assert.equal(draft.tool_output_token_limit, "200");
  assert.equal(draft.model_post_turn_compact_threshold_percent, "");
});

it("草稿校验范围与格式", async () => {
  const api = await runtime();
  const base = api.draftFrom(api.fromConfig(defaults));
  assert.deepEqual(api.parse(base).errors, {});
  for (const [key, text] of [
    ["model_post_turn_compact_threshold_percent", "0"],
    ["model_post_turn_compact_threshold_percent", "150"],
    ["model_post_turn_compact_threshold_percent", "80%"],
    ["tool_output_token_limit", "-5"],
    ["tool_output_token_limit", "1.5"],
  ]) {
    assert.ok(api.parse({ ...base, [key]: text }).errors[key], `${key}=${text}`);
  }
  const ok = api.parse({ ...base, model_post_turn_compact_threshold_percent: " 85 ", compact_prompt: "  摘要  " });
  assert.equal(ok.values.model_post_turn_compact_threshold_percent, 85);
  assert.equal(ok.values.compact_prompt, "摘要");
  assert.ok(api.parse({ ...base, compact_prompt: "字".repeat(20001) }).errors.compact_prompt);
});

it("只写改过的键，删除用 replace + null", async () => {
  const api = await runtime();
  const loaded = api.fromConfig({ ...defaults, tool_output_token_limit: 200, include_apps_instructions: false });
  const draft = { ...api.draftFrom(loaded), tool_output_token_limit: "", include_environment_context: true, compact_prompt: "保留待办" };
  const edits = api.edits(loaded, api.parse(draft).values);
  assert.deepEqual(edits, [
    { key: "compact_prompt", value: "保留待办" },
    { key: "tool_output_token_limit", value: null },
    { key: "include_environment_context", value: false },
  ]);
  assert.deepEqual(api.batch(edits), [
    { keyPath: "compact_prompt", value: "保留待办", mergeStrategy: "upsert" },
    { keyPath: "tool_output_token_limit", value: null, mergeStrategy: "replace" },
    { keyPath: "include_environment_context", value: false, mergeStrategy: "upsert" },
  ]);
  assert.deepEqual(api.edits(loaded, api.parse(api.draftFrom(loaded)).values), [], "原样不算改动");
});

function readResponse(config: Values, version: number, userConfig = config) {
  return {
    config: structuredClone(config),
    layers: [
      { name: { type: "system" }, version: "system", config: {} },
      { name: { type: "user", file: "/fixture/config.toml" }, version: String(version), config: structuredClone(userConfig) },
    ],
  };
}

function fakeClient(config: Values, { breakAfterWrite = false } = {}) {
  const writes: unknown[] = [];
  let broken = false;
  return {
    writes,
    sendRequest: async (method: string, params: { includeLayers: boolean; expectedVersion: string; edits: Array<{ keyPath: string; value: unknown }> }) => {
      if (method === "config/batchWrite") {
        assert.equal(params.expectedVersion, String(writes.length));
        writes.push(params.edits);
        for (const edit of params.edits) {
          config[edit.keyPath] = edit.value ?? (edit.keyPath.startsWith("include_") ? true : null);
        }
        broken = breakAfterWrite && writes.length === 1;
        return { status: "ok", version: String(writes.length) };
      }
      if (method === "config/read") {
        if (broken) throw new Error("invalid config");
        assert.equal(params.includeLayers, true);
        return readResponse(config, writes.length);
      }
      throw new Error(method);
    },
  };
}

it("写入后回读一致就返回新配置", async () => {
  const api = await runtime();
  const client = fakeClient({ ...defaults });
  const { config } = await api.apply(client, [{ key: "tool_output_token_limit", value: 300 }], await api.read(client));
  assert.equal(config.tool_output_token_limit, 300);
  assert.equal(client.writes.length, 1);
});

it("回读失败时把改过的键写回原值", async () => {
  const api = await runtime();
  const client = fakeClient({ ...defaults, tool_output_token_limit: 200 }, { breakAfterWrite: true });
  const previous = await api.read(client);
  await assert.rejects(api.apply(client, [{ key: "tool_output_token_limit", value: 999 }], previous), /已恢复原值/);
  assert.equal(client.writes.length, 2);
  assert.deepEqual(client.writes[1], [{ keyPath: "tool_output_token_limit", value: 200, mergeStrategy: "upsert" }]);
  assert.equal(previous.version, "2");
});

it("另一窗口写入后读取到新版本、缺版本或恢复时冲突，都不会覆盖新内容", async () => {
  const api = await runtime();
  const key = "tool_output_token_limit";
  for (const mode of ["changed", "missing", "beforeRestore"]) {
    const expected: string[] = [];
    let current = 100;
    let version = 1;
    const client = {
      async sendRequest(method: string, params: { expectedVersion: string; edits: Array<{ value: number }> }) {
        if (method === "config/read") {
          if (expected.length === 0) return readResponse({ [key]: current }, version);
          current = 300;
          version++;
          if (mode === "beforeRestore") throw Error("invalid config");
          if (mode === "missing") return { config: { [key]: current } };
          return readResponse({ [key]: current }, version);
        }
        expected.push(params.expectedVersion);
        if (params.expectedVersion !== String(version)) throw Error("配置版本冲突");
        current = params.edits[0].value;
        return { status: "ok", version: String(++version) };
      },
    };
    const baseline = await api.read(client);
    await assert.rejects(api.apply(client, [{ key, value: 200 }], baseline), /版本冲突/);
    assert.deepEqual(expected, mode === "beforeRestore" ? ["1", "2"] : ["1"]);
    assert.equal(current, 300);
  }
});

it("读取版本缺失时拒绝写入，同版本的值被覆盖时只恢复用户层", async () => {
  const api = await runtime();
  const key = "tool_output_token_limit";
  const writes: unknown[] = [];
  const client = {
    async sendRequest(method: string, params: { edits: Edit[] }) {
      if (method === "config/read") return readResponse({ [key]: 100 }, writes.length, {});
      writes.push(params.edits);
      return { status: "okOverridden", version: String(writes.length) };
    },
  };
  const before = await api.read(client);
  const edits = [{ key, value: 200 }];
  await assert.rejects(api.apply(client, edits, { ...before, version: "" }), /版本/);
  assert.equal(writes.length, 0);
  await assert.rejects(api.apply(client, edits, before), /已恢复原值/);
  assert.deepEqual(writes[1], [{ keyPath: key, value: null, mergeStrategy: "replace" }]);
});

it("按当前 profile 的版本和文件写入，回执文件切换时停止恢复", async () => {
  const api = await runtime();
  const file = "/fixture/active.config.toml";
  const key = "tool_output_token_limit";
  let writes = 0;
  const client = {
    async sendRequest(method: string, params: { expectedVersion: string; filePath: string }) {
      if (method === "config/read") {
        const profile = { name: { type: "user", file, profile: "active" }, version: "active-v1", config: { [key]: 100 } };
        const base = readResponse(profile.config, 1, {});
        return { ...base, layers: [...base.layers, profile] };
      }
      writes++;
      assert.equal(params.expectedVersion, "active-v1");
      assert.equal(params.filePath, file);
      return { status: "ok", version: "other-v1", filePath: "/fixture/other.config.toml" };
    },
  };
  await assert.rejects(api.apply(client, [{ key, value: 200 }], await api.read(client)), /文件已切换/);
  assert.equal(writes, 1);
});

const LIMIT = "agents.max_concurrent_threads_per_session";
const V2_LIMIT = "features.multi_agent_v2.max_concurrent_threads_per_session";

/** 按点号路径读写的假 app-server。 */
function nestedClient(config: Record<string, any>, { failReads = 0 } = {}) {
  const writes: Array<Array<{ keyPath: string; value: unknown }>> = [];
  let failing = failReads;
  return {
    writes,
    config,
    sendRequest: async (method: string, params: any) => {
      if (method === "config/read") {
        if (writes.length && failing > 0) { failing -= 1; throw new Error("invalid config"); }
        return readResponse(config, writes.length);
      }
      assert.equal(params.expectedVersion, String(writes.length));
      writes.push(params.edits.map(({ keyPath, value }: any) => ({ keyPath, value })));
      for (const { keyPath, value } of params.edits) {
        const parts = keyPath.split(".");
        const last = parts.pop();
        const table = parts.reduce((node: any, part: string) => (node[part] ??= {}), config);
        table[last] = value;
      }
      return { status: "ok", version: String(writes.length) };
    },
  };
}

it("子代理并发数：显示实际生效的个数，0 不让填", async () => {
  const api = await runtime();
  assert.equal(api.fromConfig(defaults)[LIMIT], null);
  assert.equal(api.fromConfig({ agents: { max_concurrent_threads_per_session: 5 } })[LIMIT], 5);
  const v2 = (table: unknown) => ({ agents: { max_concurrent_threads_per_session: 5 }, features: { multi_agent_v2: table } });
  assert.equal(api.fromConfig(v2({ enabled: true, max_concurrent_threads_per_session: 3 }))[LIMIT], 2, "v2 表里的数值优先，且含主代理");
  assert.equal(api.fromConfig(v2({ enabled: false, max_concurrent_threads_per_session: 3 }))[LIMIT], 5, "v2 关着时看 [agents]");
  assert.equal(api.fromConfig(v2(true))[LIMIT], 5);
  const base = api.draftFrom(api.fromConfig(defaults));
  assert.ok(api.parse({ ...base, [LIMIT]: "0" }).errors[LIMIT], "写 0 会让新会话全部失败");
  assert.equal(api.parse({ ...base, [LIMIT]: "8" }).values[LIMIT], 8);
});

it("子代理并发数：没写过 v2 数值就只写 [agents]，写过就一起改", async () => {
  const api = await runtime();
  const plain = nestedClient({ agents: null, features: { multi_agent_v2: true } });
  plain.config.agents = {};
  await api.apply(plain, [{ key: LIMIT, value: 5 }], await api.read(plain));
  assert.deepEqual(plain.writes[0], [{ keyPath: "agents.max_threads", value: null }, { keyPath: LIMIT, value: 5 }]);
  assert.equal(plain.config.features.multi_agent_v2, true);

  const custom = nestedClient({ agents: {}, features: { multi_agent_v2: { enabled: true, max_concurrent_threads_per_session: 3 } } });
  const snapshot = await api.apply(custom, [{ key: LIMIT, value: 5 }], await api.read(custom));
  assert.deepEqual(custom.writes[0].at(-1), { keyPath: V2_LIMIT, value: 6 });
  assert.equal(api.fromConfig(snapshot.config)[LIMIT], 5);
  const cleared = await api.apply(custom, [{ key: LIMIT, value: null }], snapshot);
  assert.equal(api.fromConfig(cleared.config)[LIMIT], null);
});

it("子代理并发数：回读失败时两处都还原", async () => {
  const api = await runtime();
  const client = nestedClient({ agents: { max_concurrent_threads_per_session: 4 }, features: { multi_agent_v2: { enabled: true, max_concurrent_threads_per_session: 3 } } }, { failReads: 1 });
  const before = await api.read(client);
  await assert.rejects(api.apply(client, [{ key: LIMIT, value: 9 }], before), /已恢复原值/);
  assert.equal(client.config.agents.max_concurrent_threads_per_session, 4);
  assert.equal(client.config.features.multi_agent_v2.max_concurrent_threads_per_session, 3);
});

it("模板非空，四处登记一致", async () => {
  const api = await runtime();
  assert.ok(api.templates.length >= 2 && api.templates.every((template) => template.text.length > 50));
  const read = (path: string) => readFile(new URL(path, import.meta.url), "utf8");
  const registry = JSON.parse(await read("../../../crates/codex-plus-core/assets/enhancement-settings.json")) as { builtins: Array<{ id: string; title: string; description: string }> };
  const entry = registry.builtins.find((item) => item.id === "context-tuning");
  assert.ok(entry);
  const builtins = await read("../../../assets/inject/renderer-inject/96-builtin-extensions.js");
  assert.match(builtins, /id: "context-tuning".*codexPlusContextTuningExtension/);
  const manifest = JSON.parse(await read("../../../assets/inject/renderer-inject/manifest.json")) as { fragments: Array<{ name: string }> };
  const names = manifest.fragments.map((fragment) => fragment.name);
  const at = names.indexOf("96-context-tuning.js");
  assert.ok(at >= 0 && at < names.indexOf("96-builtin-extensions.js"));
  const english = await read("./i18n-en.ts");
  assert.ok(english.includes(`"${entry.title}"`) && english.includes(`"${entry.description}"`));
});
