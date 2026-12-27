import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import vm from "node:vm";

const site = new URL("../../site/", import.meta.url);
const source = readFileSync(new URL("js/site.js", site), "utf8");
const tick = () => new Promise(setImmediate);
const sponsor = (title) => ({ type: "sponsor", title, url: "https://fixture.invalid/" + title, description: "fixture" });

function build(t, log, tags) {
  const root = mkdtempSync(join(tmpdir(), "codexpp-site-"));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(join(root, "site/scripts"), { recursive: true });
  mkdirSync(join(root, "site/data"));
  const script = join(root, "site/scripts/build-data.mjs");
  copyFileSync(new URL("scripts/build-data.mjs", site), script);
  writeFileSync(join(root, "CHANGELOG.md"), log);
  execFileSync(process.execPath, [script], { env: { PUBLISHED_VERSIONS: tags } });
  return JSON.parse(readFileSync(join(root, "site/data/releases.json")));
}

class Element {
  children = [];
  appendChild(element) { this.children.push(element); }
}

async function render({ data = {}, respond, lang = "zh" } = {}) {
  const version = new Element(), list = new Element(), status = new Element();
  const top = new Element(), grid = new Element(), timers = new Set(), requests = [];
  const elements = { relList: list, sponsorTop: top, sponsorGrid: respond && grid };
  vm.runInNewContext(source, {
    window: { matchMedia: () => ({ matches: false }) },
    document: {
      documentElement: { lang },
      createElement: () => new Element(),
      getElementById: (id) => elements[id],
      querySelector: (selector) => selector === "[data-sponsor-status]" ? status : null,
      querySelectorAll: (selector) => selector === "[data-site-version]" ? [version] : [],
    },
    URL, AbortController,
    setTimeout(callback, delay) {
      assert.equal(delay, 8000);
      timers.add(callback);
      return callback;
    },
    clearTimeout: (callback) => timers.delete(callback),
    async fetch(url, options) {
      if (url === "data/releases.json") return { ok: true, json: async () => data };
      requests.push(options.signal);
      return respond(options.signal, requests.length);
    },
  });
  await tick();
  return { version, list, top, grid, status, timers, requests };
}

test("官网保留预发布摘要，下载版本和唯一的 Latest 跟随公开正式版", async (t) => {
  const log = ["4.0.0", "3.0.0", "2.9.0", "2.8.0"].map((v) => "## " + v + " - 2026-12-26\n- 更新\n").join("\n");
  const data = build(t, log, JSON.stringify([
    { tagName: "v3.0.0", isPrerelease: true },
    { tagName: "v2.9.0", isLatest: false },
    { tagName: "v2.8.0", isLatest: true },
  ]));
  assert.deepEqual(data.releases.map((entry) => entry.version), ["3.0.0", "2.9.0", "2.8.0"]);
  const { version, list } = await render({ data, lang: "en" });
  assert.equal(version.textContent, "v2.8.0");
  assert.deepEqual(list.children.map((card) => card.children[0].children[2]?.textContent), [undefined, undefined, "Latest"]);
  assert.equal(list.children[2].className, "rel-card latest");
  const beta = "## 3.1.0-beta.1 - 2026-12-26\n- 预发布\n";
  assert.equal(build(t, beta + log, "v3.1.0-beta.1 v2.9.0").latest, "2.9.0");
  const onlyBeta = await render({ data: build(t, beta, "v3.1.0-beta.1") });
  assert.equal(onlyBeta.version.textContent, "");
  assert.equal(onlyBeta.list.children[0].className, "rel-card");
});

test("更新摘要保留列表续行、子项和行内文字，过滤章节标题、代码块和独立段落", (t) => {
  const log = [
    "## 1.2.3 - 2026-12-26", "前言", "### 新增", "- **新增** `api_key`", "  说明",
    "  - [文档](docs/index.md)", "### 修复", "- *修复* 两处错误", "", "另起一段",
    "```", "- 跳过代码", "```", "### 优化", "- **支持 `*.ts.net`**、`*.example.com` 和 `__name__`",
  ].join("\r\n");
  const data = build(t, log, "v1.2.3");
  assert.deepEqual(data.releases[0].items, ["新增 api_key 说明 文档", "修复 两处错误", "支持 *.ts.net、*.example.com 和 __name__"]);
});

test("多项置顶只占一个横幅，其余有效项在普通列表各出现一次", async () => {
  const [a, b, c, d] = ["A", "B", "C", "D"].map(sponsor);
  const payload = { top_ad: [null, a, b, b, d], ads: [a, b, c] };
  const page = await render({ respond: () => ({ ok: true, json: async () => payload }) });
  assert.deepEqual(page.top.children.map((card) => card.href), [a.url]);
  assert.deepEqual(page.grid.children.map((card) => card.href), [b.url, d.url, c.url]);
  assert.equal(page.timers.size, 0);
});

test("生产官网跳过结构非法的主赞助源并回退到第二源", async () => {
  const fallback = sponsor("结构校验后的备用源");
  const page = await render({
    respond: (_, attempt) => attempt === 1
      ? { ok: true, json: async () => ({ unexpected: true }) }
      : { ok: true, json: async () => ({ ads: [fallback] }) },
  });
  assert.equal(page.top.children.length, 0);
  assert.deepEqual(page.grid.children.map((card) => card.href), [new URL(fallback.url).href]);
  assert.equal(page.requests.length, 2);
  assert.equal(page.timers.size, 0);
});

test("生产官网把空 ads 数组视为合法数据并显示空状态", async () => {
  const page = await render({
    respond: () => ({ ok: true, json: async () => ({ ads: [] }) }),
  });
  assert.equal(page.requests.length, 1);
  assert.equal(page.top.children.length, 0);
  assert.equal(page.grid.children.length, 0);
  assert.equal(page.status.textContent, "暂无有效赞助商。");
  assert.equal(page.timers.size, 0);
});

test("生产官网在所有来源结构非法时显示加载失败", async () => {
  const page = await render({
    respond: () => ({ ok: true, json: async () => ({ unexpected: true }) }),
  });
  assert.equal(page.requests.length, 3);
  assert.match(page.status.textContent, /暂时无法加载/);
  assert.equal(page.timers.size, 0);
});

test("赞助商正文读取超时后切换来源，所有来源超时后显示失败提示并释放定时器", async () => {
  const stalled = (signal) => new Promise((_, reject) => signal.addEventListener("abort", () => reject(Error("timeout"))));
  for (const recover of [true, false]) {
    const page = await render({
      respond: (signal, attempt) => {
        if (attempt === 2 && recover) return { ok: true, json: async () => ({ ads: [sponsor("ok")] }) };
        if (attempt === 3) return stalled(signal);
        return { ok: true, json: () => stalled(signal) };
      },
    });
    for (let attempt = 0; attempt < (recover ? 1 : 3); attempt++) {
      assert.equal(page.timers.size, 1);
      page.timers.values().next().value();
      await tick();
      assert.ok(page.requests[attempt].aborted);
    }
    assert.equal(page.requests.length, recover ? 2 : 3);
    assert.equal(page.timers.size, 0);
    if (recover) assert.equal(page.grid.children[0].href, sponsor("ok").url);
    else assert.match(page.status.textContent, /暂时无法加载/);
  }
});
