import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { loadCachedAds, saveCachedAds, ADS_CACHE_STORAGE_KEY } from "./ads-cache.ts";
import { sponsorPresetForAd } from "./presets.ts";
import { toGatewayPreset } from "./gateway-model.ts";
import { EN_PLAIN, EN_TEMPLATE } from "./i18n-en.ts";
import type { AdsResult } from "./app-types.ts";

function memoryStorage() {
  const map = new Map<string, string>();
  return {
    getItem: (key: string) => map.get(key) ?? null,
    setItem: (key: string, value: string) => { map.set(key, value); },
    removeItem: (key: string) => { map.delete(key); },
  };
}

const sampleAds = (expiresAt: string): AdsResult => ({
  status: "ok",
  message: "ok",
  version: 7,
  topAd: {
    id: "jojo",
    type: "sponsor",
    title: "JOJO Code",
    description: "desc",
    url: "https://jojocode.com/",
    expires_at: expiresAt,
    preset: {
      id: "jojocode-max",
      name: "JOJO Code",
      baseUrl: "https://max2.jojocode.com/v1",
      protocol: "responses",
      model: "",
      websiteUrl: "https://max2.jojocode.com/",
      apiKeyUrl: "https://max2.jojocode.com/",
    },
  },
  topAds: [
    {
      id: "jojo",
      type: "sponsor",
      title: "JOJO Code",
      description: "desc",
      url: "https://jojocode.com/",
      expires_at: expiresAt,
      preset: {
        id: "jojocode-max",
        name: "JOJO Code",
        baseUrl: "https://max2.jojocode.com/v1",
        protocol: "responses",
        model: "",
        websiteUrl: "https://max2.jojocode.com/",
        apiKeyUrl: "https://max2.jojocode.com/",
      },
    },
  ],
  ads: [
    {
      id: "runapi",
      type: "sponsor",
      title: "RunAPI",
      description: "desc",
      url: "https://runapi.host/register?aff=AWJq",
      expires_at: expiresAt,
      preset: {
        id: "runapi",
        name: "RunAPI",
        baseUrl: "https://runapi.host/v1",
        protocol: "responses",
        model: "gpt-5.5",
        websiteUrl: "https://runapi.host",
        apiKeyUrl: "https://runapi.host/register?aff=AWJq",
      },
    },
  ],
});

test("本地推荐缓存：保存成功清单，读取时自动过滤已过期条目，失败结果不覆盖已有缓存", () => {
  const storage = memoryStorage();
  saveCachedAds(sampleAds("2026-12-20"), storage);

  // 未过期可恢复
  const restored = loadCachedAds(storage, new Date(2026, 11, 20, 23, 59));
  assert.ok(restored);
  assert.equal(restored.topAd?.id, "jojo");
  assert.equal(restored.ads.length, 1);

  // 失败结果不覆盖已有缓存
  saveCachedAds({ status: "failed", message: "timeout", version: 1, ads: [] }, storage);
  assert.ok(loadCachedAds(storage, new Date(2026, 11, 20, 12, 0)));

  // 过期次日自动过滤为空
  assert.equal(loadCachedAds(storage, new Date(2026, 11, 21, 0, 1)), null);

  // 远端明确返回成功空清单时清掉旧缓存
  saveCachedAds({ status: "ok", message: "empty", version: 7, ads: [] }, storage);
  assert.equal(storage.getItem(ADS_CACHE_STORAGE_KEY), null);
});

test("单条广告解析为预设且缺失 apiKeyUrl 时兜底 websiteUrl", () => {
  const ad = {
    id: "apikey",
    type: "sponsor",
    title: "APIKEY.FUN",
    description: "d",
    url: "https://apikey.fan/register?aff=CODEX",
    preset: {
      id: "apikeyfun",
      name: "APIKEY.FUN",
      baseUrl: "https://api.apikey.fan/v1",
      protocol: "responses",
      model: "gpt-5.5",
      websiteUrl: "https://apikey.fan",
    },
  };
  const parsed = sponsorPresetForAd(ad, new Date(2026, 11, 9));
  assert.ok(parsed);
  const gw = toGatewayPreset(parsed, "sponsor");
  assert.equal(gw.apiKeyUrl, "https://apikey.fan");
});

test("ProviderFormDialog 与 HomeScreen 接通可点击「获取 Key」与首页「配置 Key」一键接入", () => {
  const form = readFileSync(new URL("./ProviderFormDialog.tsx", import.meta.url), "utf8");
  const home = readFileSync(new URL("./HomeScreen.tsx", import.meta.url), "utf8");
  const providers = readFileSync(new URL("./GatewayProviders.tsx", import.meta.url), "utf8");
  const app = readFileSync(new URL("./App.tsx", import.meta.url), "utf8");

  // 1. ProviderFormDialog 顶部副标题与 API Key 标题行均有可点击的外部跳转
  assert.match(form, /invoke\("open_external_url", \{ url: keyUrl \}\)/);
  assert.match(form, /className="pf-head-link" onClick=\{openKeyUrl\}/);
  assert.match(form, /onClick=\{openKeyUrl\}[\s\S]*?\{t\("获取 Key"\)\}/);

  // 2. HomeScreen 懒加载 ProviderAdder，并支持 initialPreset 直接打开对应赞助商表单
  assert.match(home, /const HomeProviderAdder = lazy\(\(\) => import\("\.\/GatewayProviders"\)/);
  assert.match(home, /className="home-hero-setup"/);
  assert.match(home, /className="home-sponsor-setup"/);
  assert.match(home, /initialPreset=\{setupPreset\}/);
  assert.match(providers, /initialPreset\?: GatewayPreset/);

  // 3. App 启动先读缓存，refreshAds 仅成功时覆盖与落盘
  assert.match(app, /useState<AdsResult \| null>\(\(\) => loadCachedAds\(\)\)/);
  assert.match(app, /if \(isSuccessStatus\(result\.status\)\) \{\n\s*setAds\(result\);\n\s*setSponsorAds\(result\);\n\s*saveCachedAds\(result\);/);

  // 4. 新增文案英文词典完整
  assert.ok(EN_PLAIN["获取 Key"]);
  assert.ok(EN_PLAIN["配置 Key"]);
  assert.ok(EN_TEMPLATE["直接配置 {0}"]);
});
