import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { loadCachedAds, saveCachedAds, ADS_CACHE_STORAGE_KEY } from "./ads-cache.ts";
import { sponsorPresets } from "./presets.ts";
import { gatewayPresets } from "./gateway-model.ts";
import { EN_PLAIN } from "./i18n-en.ts";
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

  const restored = loadCachedAds(storage, new Date(2026, 11, 20, 23, 59));
  assert.ok(restored);
  assert.equal(restored.topAd?.id, "jojo");
  assert.equal(restored.ads.length, 1);

  saveCachedAds({ status: "failed", message: "timeout", version: 1, ads: [] }, storage);
  assert.ok(loadCachedAds(storage, new Date(2026, 11, 20, 12, 0)));

  assert.equal(loadCachedAds(storage, new Date(2026, 11, 21, 0, 1)), null);

  saveCachedAds({ status: "ok", message: "empty", version: 7, ads: [] }, storage);
  assert.equal(storage.getItem(ADS_CACHE_STORAGE_KEY), null);
});

test("带时区的推荐在指定时刻同时从缓存和供应商预设过期", () => {
  const storage = memoryStorage();
  const ads = sampleAds("2026-12-20T16:30:00+08:00");
  saveCachedAds(ads, storage);
  const before = new Date("2026-12-20T08:29:59.999Z");
  const expired = new Date("2026-12-20T08:30:00Z");
  assert.ok(loadCachedAds(storage, before));
  assert.ok(sponsorPresets(ads, before).length);
  assert.equal(loadCachedAds(storage, expired), null);
  assert.deepEqual(sponsorPresets(ads, expired), []);
});

test("赞助商预设缺失 apiKeyUrl 时回落到 websiteUrl", () => {
  const presets = sponsorPresets({
    ads: [
      {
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
      },
    ],
  }, new Date(2026, 11, 9));
  const gw = gatewayPresets(presets).find((item) => item.key === "apikeyfun");
  assert.ok(gw);
  assert.equal(gw.apiKeyUrl, "https://apikey.fan");
});

test("ProviderFormDialog 接通可点击「获取 Key」，App 启动先读缓存且失败不覆盖", () => {
  const form = readFileSync(new URL("./ProviderFormDialog.tsx", import.meta.url), "utf8");
  const app = readFileSync(new URL("./App.tsx", import.meta.url), "utf8");

  assert.match(form, /invoke\("open_external_url", \{ url: keyUrl \}\)/);
  assert.match(form, /className="pf-head-link" onClick=\{openKeyUrl\}/);
  assert.match(form, /onClick=\{openKeyUrl\}[\s\S]*?\{t\("获取 Key"\)\}/);

  assert.match(app, /useState<AdsResult \| null>\(\(\) => loadCachedAds\(\)\)/);
  assert.match(app, /if \(isSuccessStatus\(result\.status\)\) \{\n\s*setAds\(result\);\n\s*setSponsorAds\(result\);\n\s*saveCachedAds\(result\);/);

  assert.ok(EN_PLAIN["获取 Key"]);
});
