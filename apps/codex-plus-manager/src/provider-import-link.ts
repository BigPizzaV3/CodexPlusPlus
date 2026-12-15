import { invoke } from "@tauri-apps/api/core";
import type { GatewayPoolEntry } from "./gateway-model";
import type { Notify } from "./gateway-ui";
import { t } from "./i18n";

const placeholder = "YOUR_API_KEY";
const wireApis = { responses: "responses", chatCompletions: "chat", anthropicMessages: "anthropic", gemini: "gemini" };

function parseUrl(value: string) {
  try { return new URL(value); } catch { return null; }
}

export function canSharePoolProvider(entry: GatewayPoolEntry) {
  return !entry.account && !entry.official && !entry.credentials?.some(item => item.kind === "account") && !!entry.baseUrl.trim();
}

// 只取公开字段。地址中的鉴权信息不会被 API Key 占位符覆盖，遇到可疑配置直接拒绝分享。
function publicFields(entry: GatewayPoolEntry) {
  const name = entry.name.trim();
  const baseUrl = entry.baseUrl.trim().replace(/\/+$/, "");
  const models = entry.models.map(model => model.trim()).filter(Boolean);
  if (!canSharePoolProvider(entry) || !name || !/^https?:\/\//i.test(baseUrl)) return null;
  const url = parseUrl(baseUrl);
  if (!url || url.username || url.password || /[\s@?#%\\]/.test(baseUrl)) return null;
  const looksSensitive = /[\r\n@?&#=%]|\b(?:bearer\s|sk-|gh[pousr]_|AIza|eyJ[\w-]+\.)|[a-z0-9]{32,}/i;
  if ([name, baseUrl, ...models].some(value => looksSensitive.test(value))) return null;
  if (/(?:^|\/)(?:api[-_]?key|key|access[-_]?token|token|secret|auth|password)(?:[/:]|$)/i.test(url.pathname)) return null;
  return { name, baseUrl, apiKey: placeholder, wireApi: wireApis[entry.protocol], targetPool: true, model: models[0] ?? "", modelList: models.join("\n") };
}

// 只接受原生生成器按约定返回的字段，不把错误信息、意外附带的参数或重复的 Key 写入剪贴板。
function matchesProviderLink(link: string, input: NonNullable<ReturnType<typeof publicFields>>) {
  const url = parseUrl(link);
  if (!url || !link.startsWith("codexplusplus://v1/import/provider?") || url.hash) return false;
  const expected = new Map(Object.entries({ name: input.name, baseUrl: input.baseUrl, apiKey: placeholder, wireApi: input.wireApi, target: "pool" }));
  if (input.model) expected.set("model", input.model);
  if (input.modelList) expected.set("models", input.modelList.replaceAll("\n", ","));
  for (const [key, value] of url.searchParams) {
    if (expected.get(key) !== value) return false;
    expected.delete(key);
  }
  return expected.size === 0;
}

export async function copyProviderImportLink(entry: GatewayPoolEntry, notify: Notify) {
  const payload = publicFields(entry);
  if (!payload) {
    await notify(t("复制失败"), t("请检查供应商名称、地址和模型名，移除凭据、查询参数或片段后再分享。"), "failed");
    return;
  }
  try {
    const result = await invoke<{ status: string; url?: string }>("resource_import_request", { action: "buildProviderLink", payload });
    if (result?.status !== "ok" || !result.url || !matchesProviderLink(result.url, payload)) throw new Error();
    await navigator.clipboard.writeText(result.url);
  } catch {
    await notify(t("复制失败"), t("复制失败，请重试。"), "failed");
    return;
  }
  await notify(t("已复制链接"), t("链接包含供应商名称、地址和模型列表。导入后请自行填写 API Key。"), "ok");
}
