import assert from "node:assert/strict";
import { describe, it } from "node:test";
import { readFile } from "node:fs/promises";
import ts from "typescript";

import {
  defaultDreamSkinTheme,
  normalizeDreamSkinTheme,
} from "./dream-skin.ts";
import { readAppSource } from "./app-source.test-helper.ts";

const inject = new URL("../../../assets/inject/", import.meta.url);
const style = await readFile(new URL("dream-skin-runtime.js", inject), "utf8");
const page = await readFile(new URL("renderer-inject/96-dream-skin-page.js", inject), "utf8");
const photo = "data:image/webp;base64,UklGRg==";

function skinRuntime(document: object) {
  const window = {
    innerWidth: 1000, innerHeight: 800,
    __CODEX_PLUS_EXTERNAL_DREAM_SKIN_RUNTIME__: true,
    __CODEX_PLUS_DREAM_SKIN_THEME__: { companion: { dataUrl: photo, width: 80 } },
  };
  return new Function("window", "document", "codexPlusDreamSkinRevision", "codexPlusBackendSettingsLoaded", `
    ${style}
    codexPlusSettings = () => ({ dreamSkinEnabled: true });
    return { window, refresh: refreshDreamSkin, config: dreamSkinCompanionConfig,
      main: ensureDreamSkinMainSurface, clear: clearDreamSkinMainSurfaceCompatibility };
  `)(window, document, "test", true);
}

function skinPage(platform = "windows") {
  const root = { isConnected: true, innerHTML: "", closest: () => null, querySelector: () => null };
  const calls: unknown[] = [];
  const bridge = async (route: string, payload: unknown) => {
    calls.push([route, payload]);
    return { status: "ok", themes: [], config: { name: "Test", id: "test" } };
  };
  class Reader {
    result = "";
    onload = () => {};
    readAsDataURL(file: { content: string }) { this.result = file.content; this.onload(); }
  }
  const api = new Function("codexPlusDreamSkinPlatform", "postJson", "FileReader", "escapeHtml", "root", `
    ${page}
    codexPlusSkinState.root = root;
    return { load: codexPlusSkinLoad, edit: codexPlusSkinEdit, change: codexPlusSkinHandleChange,
      input: codexPlusSkinHandleInput, save: codexPlusSkinSave, install: codexPlusSkinInstall };
  `)(platform, bridge, Reader, String, root);
  return { root, calls, api };
}

describe("optional skin extension (#3825)", () => {
  it("keeps a fresh renderer free of the engine and releases it after confirmed removal", async () => {
    const base = await readFile(new URL("renderer-inject.js", inject), "utf8");
    assert.doesNotMatch(base, /function (refreshDreamSkin|installDreamSkin|ensureDreamSkinCompanion)\(/);
    assert.equal(base.split("// Dream skin runtime: optional module (#3825).").length, 2);
    const root = { isConnected: true, innerHTML: "", closest: () => null };
    const actions: string[] = [];
    let confirmed = false;
    let installed = false;
    let detached = 0;
    const ask = async ({ options }: { options: Array<{ value: string }> }) => confirmed ? options[0] : null;
    const post = async (route: string, payload: { action: string; confirmed?: boolean }) => {
      assert.equal(route, "/dream-skin");
      actions.push(payload.action);
      if (payload.action !== "overview") {
        assert.equal(payload.confirmed, true);
        installed = payload.action === "installModule";
      }
      return { status: "ok", moduleInstalled: installed, enabled: false, themes: [] };
    };
    class Button {
      dataset = { skinAction: "module" };
      closest(selector: string) { return selector === "[data-skin-action]" ? this : null; }
    }
    const api = new Function("root", "codexPlusDreamSkinPlatform", "postJson", "escapeHtml", "codexPlusAsk", "Element", "detachCodexPlusDreamSkinRuntime",
      page + "\ncodexPlusSkinState.root = root; return { state: codexPlusSkinState, load: codexPlusSkinLoad, click: codexPlusSkinHandleClick }"
    )(root, "windows", post, String, ask, Button, () => { detached++; });
    await api.load();
    assert.ok(root.innerHTML.includes("皮肤拓展"));
    assert.doesNotMatch(root.innerHTML, /data-skin-tab|data-skin-action="sample"|data-skin-action="toggle"/);
    await api.click({ target: new Button(), isTrusted: true });
    confirmed = true;
    await api.click({ target: new Button(), isTrusted: false });
    assert.deepEqual(actions, ["overview"]);
    await api.click({ target: new Button(), isTrusted: true });
    assert.equal(api.state.data.enabled, false);
    assert.ok(root.innerHTML.includes('data-skin-action="sample"'));
    api.state.previews = { some: photo };
    api.state.market = { entries: [photo] };
    const before = detached;
    await api.click({ target: new Button(), isTrusted: true });
    assert.equal(detached, before + 1);
    assert.deepEqual(api.state.previews, {});
    assert.equal(api.state.market, null);
    assert.doesNotMatch(root.innerHTML, /data-skin-tab|data-skin-action="sample"|data-skin-action="toggle"/);
    assert.deepEqual(actions, ["overview", "installModule", "uninstallModule"]);
  });
});

describe("dream skin theme helpers", () => {
  it("uses the Codex-Dream-Skin theme.json defaults", () => {
    const theme = defaultDreamSkinTheme();

    assert.equal(theme.schemaVersion, 1);
    assert.equal(theme.name, "Dream Skin");
    assert.equal(theme.stylePreset, undefined);
    assert.equal(theme.brandSubtitle, "CODEX DREAM SKIN");
    assert.equal(theme.colors!.accent, "#E25563");
  });

  it("restores an invalid color without dropping valid text", () => {
    const base = defaultDreamSkinTheme();
    const theme = normalizeDreamSkinTheme({
      ...base,
      name: "My Theme",
      colors: { ...base.colors!, accent: "javascript:bad" },
    });

    assert.equal(theme.name, "My Theme");
    assert.equal(theme.colors!.accent, "#E25563");
  });

  it("keeps only the rescue entry and the dreamskin:// confirmation in the manager", async () => {
    // 皮肤界面已移到 Codex 里（Codex++ → 设置 → 皮肤）；管理器不再列主题、激活主题。
    const app = readAppSource();

    assert.doesNotMatch(app, /"list_dream_skin_themes"/);
    assert.doesNotMatch(app, /"activate_dream_skin_theme"/);
    assert.match(app, /"restore_dream_skin"/);
    assert.match(app, /"activate_installed_dream_skin_theme"/);
    assert.match(app, /"confirm_pending_dream_skin_community"/);
    assert.match(app, /皮肤已移到 Codex 里：打开 Codex 左侧的 Codex\+\+ → 设置 → 皮肤/);
    // 网页一键换肤确认框的安装中状态：进度条不带具体数值（不确定进度）。
    assert.match(app, /installPending=\{dreamSkinCommunityInstalling\}/);
    assert.match(app, /className="dream-skin-install-progress-bar" role="progressbar"/);
    assert.doesNotMatch(app, /dream-skin-install-progress-bar[^>]*aria-valuenow/);
    const css = await readFile(new URL("./styles.css", import.meta.url), "utf8");
    assert.match(css, /\.dream-skin-install-progress-bar > div\s*\{[^}]*animation:\s*task-progress-indeterminate/s);
  });

  it("embeds upstream renderers with the community compatibility CSS", async () => {
    const assets = await readFile(new URL("../../../crates/codex-plus-core/src/assets.rs", import.meta.url), "utf8");
    const paths = [...assets.matchAll(/include_str!\s*\(\s*"([^"]+\/renderer-inject\.js)"/g)].map(([, path]) => path);
    for (const engine of ["dream-skin/windows", "dream-skin/macos", "cidala-tiger/windows", "cidala-tiger/macos", "snow-skin", "glass-vision"]) {
      assert.ok(paths.some((path) => path.endsWith(`/upstream/${engine}/renderer-inject.js`)), engine);
    }
    assert.doesNotMatch(assets, /assets\/inject\/themes\//);
    assert.match(assets, /__DREAM_SKIN_CSS_JSON__/);
    assert.match(assets, /__GLASS_VISION_CSS_JSON__/);
    assert.match(assets, /\{compiled\}\\n\{DREAM_SKIN_COMMUNITY_COMPAT_CSS\}/);
    const { window } = skinRuntime({});
    assert.equal(typeof window.__CODEX_PLUS_CLEAR_DREAM_SKIN__, "function");
  });

  it("preserves target-only theme fields without rewriting them", () => {
    const theme = normalizeDreamSkinTheme({
      schemaVersion: 1,
      id: "target-theme",
      name: "Target Theme",
      brandSubtitle: "TARGET",
      tagline: "Target tagline",
      projectPrefix: "project · ",
      projectLabel: "Select project",
      statusText: "ONLINE",
      quote: "EXACT",
      appearance: "dark",
      art: { focusX: 0.72, focusY: 0.45, safeArea: "left", taskMode: "ambient" },
      palette: { accent: "#123456", custom: "keep" },
      promoTitle: "Sponsor",
      promoSub: "sponsor.example",
      promoUrl: "https://sponsor.example",
      companion: {
        dataUrl: "data:image/webp;base64,UklGRg==",
        width: 96,
        side: "right",
      },
      customTargetField: { nested: true },
    });

    assert.equal(theme.colors, undefined);
    assert.equal(theme.stylePreset, undefined);
    assert.deepEqual(theme.art, { focusX: 0.72, focusY: 0.45, safeArea: "left", taskMode: "ambient" });
    assert.deepEqual(theme.palette, { accent: "#123456", custom: "keep" });
    assert.deepEqual(theme.companion, {
      dataUrl: "data:image/webp;base64,UklGRg==",
      width: 96,
      side: "right",
    });
    assert.deepEqual(theme.customTargetField, { nested: true });
  });

  it("positions the external theme photo at the lowest visible composer and removes it when hidden", () => {
    const composers = new Map([
      [".composer-footer", { width: 400, height: 80, left: 200, right: 600, bottom: 450 }],
      [".composer-surface-chrome", { width: 400, height: 100, left: 300, right: 700, bottom: 700 }],
    ]);
    const image = { id: "", style: {} as Record<string, string>, naturalWidth: 0, naturalHeight: 0,
      src: "", onload() {}, setAttribute() {}, remove() { mounted = false; } };
    let mounted = false;
    const { refresh, window } = skinRuntime({
      querySelector: () => null,
      querySelectorAll: (selector: string) => selector.split(",").flatMap((part) => {
        const rect = composers.get(part.trim());
        return rect ? [{ getBoundingClientRect: () => rect }] : [];
      }),
      createElement(tag: string) { assert.equal(tag, "img"); return image; },
      body: { appendChild() { assert.equal(mounted, false); mounted = true; } },
      getElementById: (id: string) => mounted && id === image.id ? image : null,
    });
    refresh();
    assert.ok(mounted);
    assert.equal(image.id, "codex-dream-skin-companion");
    assert.equal(image.src, photo);
    assert.equal(image.style.left, "712px");
    assert.equal(image.style.top, "620px");
    Object.assign(image, { naturalWidth: 100, naturalHeight: 180 });
    image.onload();
    assert.equal(image.style.top, "556px");
    window.innerHeight = 650;
    refresh();
    assert.equal(image.style.top, "498px", "按渲染高度保留视口底边距");
    composers.get(".composer-surface-chrome")!.height = 0;
    refresh();
    assert.equal(image.style.left, "612px");
    assert.equal(image.style.top, "306px");
    composers.clear();
    refresh();
    assert.equal(mounted, false);
  });

  it("allows only bounded inline photo data and rejects disabled companions", () => {
    const { config } = skinRuntime({});
    for (const type of ["png", "jpeg", "gif", "webp"]) {
      const dataUrl = `data:image/${type};base64,AAAA`;
      assert.equal(config({ companion: { dataUrl } }).dataUrl, dataUrl);
    }
    for (const dataUrl of ["file:///image", "https://example.org/image", "data:image/svg+xml;base64,AAAA", `${photo}!`, photo + "A".repeat(240000)]) {
      assert.equal(config({ companion: { dataUrl } }), null);
    }
    assert.equal(config({ companion: { dataUrl: photo, enabled: false } }), null);
  });

  it("prefers the shell attribute without a sidebar, supports both class formats and cleans only its own marker (#2893)", () => {
    const classes = new Set<string>(), attrs = new Map<string, string>();
    const shell = { classList: { add: (name: string) => classes.add(name), remove: (name: string) => classes.delete(name) },
      setAttribute: (key: string, value: string) => attrs.set(key, value), removeAttribute: (key: string) => attrs.delete(key) };
    const marker = "data-codex-plus-dream-skin-main-surface";
    const matches = new Map<string, object>([["main[data-app-shell-main-surface]", shell], ['main[class*="_MainContentSurface_"]', {}]]);
    const { main, clear } = skinRuntime({
      querySelector: (selector: string) => selector.split(",").map((part) => matches.get(part.trim())).find(Boolean),
      querySelectorAll: (selector: string) => selector === `main[${marker}="true"]` && attrs.has(marker) ? [shell] : [],
    });
    assert.equal(main(), shell);
    assert.equal(attrs.get(marker), "true");
    assert.ok(classes.has("main-surface"));
    clear();
    assert.equal(classes.size + attrs.size, 0);
    for (const selector of ['main[class*="_MainContentSurface_"]', 'main[class^="MainContentSurface-"]', 'main[class*=" MainContentSurface-"]']) {
      matches.clear();
      matches.set(selector, shell);
      assert.equal(main(), shell, selector);
      clear();
    }
    matches.set("main.main-surface", shell);
    classes.add("main-surface");
    assert.equal(main(), shell);
    clear();
    assert.ok(classes.has("main-surface"));
  });

  it("keeps Windows shell, composer, message and top-fade selectors in their intended roles", async () => {
    const renderer = await readFile(new URL("upstream/dream-skin/windows/renderer-inject.js", inject), "utf8");
    const css = await readFile(new URL("upstream/dream-skin/windows/dream-skin.css", inject), "utf8");
    const contract = JSON.parse(renderer.match(/\bSELECTOR_CONTRACT\s*=\s*(\{.*?\});/s)![1]);
    assert.equal(contract.schema, "codex-dream-skin-selectors/1");
    const selectors = new Map<string, string>(contract.selectors.map(({ key, selector }: { key: string; selector: string }) => [key, selector]));
    for (const [key, part] of [["shell-main", "data-app-shell-main-surface"], ["shell-main", "_MainContentSurface_"],
      ["composer-chrome", "_ComposerLayoutRoot_"], ["message", "data-local-conversation-final-assistant"], ["message", "data-local-conversation-user-anchor"]]) {
      assert.ok(selectors.get(key)?.includes(part), `${key} 缺少 ${part}`);
    }
    assert.match(renderer, /data-ds-part/);
    assert.match(renderer, /MutationObserver/);
    for (const token of ["_MainContentTopFade_", "_ComposerLayoutBody_", 'data-markdown-table="true"', "_StickyActionBar_"]) assert.ok(css.includes(token), token);
    assert.match(css, /_Toolbar_[^{]*> \*\s*\{/);
    assert.match(css, /data-composer-home-utility-bar-position="above"[^{]*\{[^}]*box-sizing:\s*border-box/);
    assert.match(css, /data-ds-part="home"[^{]*\{[^}]*overflow:\s*hidden\s*!important/);
  });

  it("renders platform-specific editor controls and keeps the rescue page credits", async () => {
    const source = readAppSource();
    for (const text of ["Fei-Away/Codex-Dream-Skin", "MIT License", "第三方图片"]) assert.ok(source.includes(text), text);
    assert.doesNotMatch(source, /暂停皮肤|继续皮肤|pauseDreamSkin/);
    for (const platform of ["windows", "macos"]) {
      const { root, api } = skinPage(platform);
      await api.load();
      await api.edit({ key: "test" });
      const html = root.innerHTML;
      for (const text of ["主题名称", "品牌副标题", "主题标语", "项目前缀", "项目按钮文字", "状态文字", "引用文字", "恢复 Codex 原始外观"]) assert.ok(html.includes(text), text);
      const choices = [...html.matchAll(/data-skin-choice="appearance" data-value="([^"]+)">([^<]+)/g)].map(([, id, label]) => [id, label]);
      assert.deepEqual(choices, platform === "windows" ? [["auto", "自动"], ["light", "亮色"], ["dark", "暗色"]] : []);
      assert.equal(html.includes("跟随图片配色"), platform === "windows");
      assert.equal(html.includes('data-skin-field="colors.accent"'), platform === "macos");
    }
  });

  it("clamps companion edits like the renderer and sends only file contents to the private bridge", async () => {
    const { config } = skinRuntime({});
    for (const [value, width, offsetX, offsetY] of [[-999, 48, -48, -160], [999, 160, 48, 160]]) {
      const { root, api, calls } = skinPage();
      await api.load();
      await api.edit({ key: "test" });
      assert.ok(root.innerHTML.includes('data-skin-file="companion"'));
      const file = { type: "image/webp", name: "test.webp", path: "/private/test.webp", content: photo, size: 4 };
      for (const skinFile of ["companion", "media"]) await api.change({ target: { dataset: { skinFile }, files: [file] } });
      assert.ok(root.innerHTML.includes(`src="${photo}"`));
      assert.ok(root.innerHTML.includes('data-skin-action="companion-toggle"'));
      for (const key of ["width", "offsetX", "offsetY"]) {
        const skinField = `companion.${key}`;
        assert.ok(root.innerHTML.includes(`data-skin-field="${skinField}"`));
        api.input({ target: { dataset: { skinField }, value: String(value), closest: () => null } });
      }
      const expected = { dataUrl: photo, side: "right", width, offsetX, offsetY };
      assert.deepEqual(config({ companion: { ...expected, width: value, offsetX: value, offsetY: value } }), expected);
      await api.save(false);
      assert.deepEqual(calls, [
        ["/dream-skin", { action: "overview" }], ["/dream-skin", { action: "load", key: "test" }],
        ["/dream-skin", { action: "save", config: { id: "test", name: "Test", companion: { ...expected, enabled: true } }, media: { name: file.name, data: "UklGRg==" } }],
      ]);
    }
  });

  it("keeps both catalogs on the skin bridge and never consumes local paths", async () => {
    const { root, calls, api } = skinPage();
    await api.load();
    for (const [kind, label, action] of [["market", "主题市场", "installMarket"], ["community", "DreamSkin 社区", "installCommunity"]]) {
      assert.ok(root.innerHTML.includes(`data-skin-tab="${kind}">${label}`));
      await api.install(kind, "sample");
      assert.deepEqual(calls.at(-2), ["/dream-skin", { action, id: "sample" }]);
      assert.deepEqual(calls.at(-1), ["/dream-skin", { action: "overview" }]);
    }
    // 其他动作同样只能经专属桥接；拓展调用的拒绝路径在 renderer-inject.test.ts 实测。
    assert.deepEqual([...page.matchAll(/\bpostJson\s*\(\s*([^,]+)/g)].map(([, route]) => route), ['"/dream-skin"']);
    assert.doesNotMatch(page, /path/i);
  });

  it("restores with the current launch ports and marks restart pending only on success", async () => {
    const source = ts.createSourceFile("App.tsx", await readFile(new URL("App.tsx", import.meta.url), "utf8"), ts.ScriptTarget.Latest, true);
    const handlers: string[] = [];
    function visit(node: ts.Node) {
      if (ts.isVariableDeclaration(node) && ["dreamSkinRequest", "restoreDreamSkin"].includes(node.name.getText())) handlers.push(`const ${node.getText()};`);
      ts.forEachChild(node, visit);
    }
    visit(source);
    const js = ts.transpileModule(handlers.join("\n"), { compilerOptions: { target: ts.ScriptTarget.ESNext } }).outputText;
    for (const status of ["ok", "failed"]) {
      const calls: unknown[] = [], pending: boolean[] = [], notices: unknown[] = [];
      const restore = new Function("call", "setDreamSkinRestartPending", "showResultNotice", `
        const overview = { latest_launch: { debug_port: 9333, helper_port: 58000 } };
        const run = fn => fn(), refreshSettings = () => {}, t = x => x, isSuccessStatus = status => status === "ok";
        ${js}
        return restoreDreamSkin;
      `)(
        (...args: unknown[]) => { calls.push(args); return { status, restartRequired: status === "ok" }; },
        (flag: boolean) => pending.push(flag),
        (_title: string, result: unknown) => notices.push(result),
      );
      await restore();
      assert.deepEqual(calls, [["restore_dream_skin", { request: { debugPort: 9333, helperPort: 58000 } }]]);
      assert.deepEqual(notices, [{ status, restartRequired: status === "ok" }]);
      assert.deepEqual(pending, status === "ok" ? [true] : []);
    }
    assert.match(readAppSource(), /skinRestartPending=\{dreamSkinRestartPending\}/);
    const commands = await readFile(new URL("../src-tauri/src/commands.rs", import.meta.url), "utf8");
    const restoreCommand = commands.match(/pub async fn restore_dream_skin\b[^]*?^\}/m)?.[0];
    assert.ok(restoreCommand);
    assert.doesNotMatch(restoreCommand, /reload_dream_skin_live/);
  });

  it("only sets restart pending on restore when backend reports restartRequired", async () => {
    const source = ts.createSourceFile("App.tsx", await readFile(new URL("App.tsx", import.meta.url), "utf8"), ts.ScriptTarget.Latest, true);
    const handlers: string[] = [];
    function visit(node: ts.Node) {
      if (ts.isVariableDeclaration(node) && ["dreamSkinRequest", "restoreDreamSkin"].includes(node.name.getText())) handlers.push(`const ${node.getText()};`);
      ts.forEachChild(node, visit);
    }
    visit(source);
    const js = ts.transpileModule(handlers.join("\n"), { compilerOptions: { target: ts.ScriptTarget.ESNext } }).outputText;
    for (const [restartRequired, expectedPending] of [[false, false], [true, true]] as const) {
      const pending: boolean[] = [];
      const restore = new Function("call", "setDreamSkinRestartPending", "showResultNotice", `
        const overview = { latest_launch: { debug_port: 9333, helper_port: 58000 } };
        const run = fn => fn(), refreshSettings = () => {}, t = x => x, isSuccessStatus = status => status === "ok";
        ${js}
        return restoreDreamSkin;
      `)(() => ({ status: "ok", restartRequired, message: "" }), (flag: boolean) => pending.push(flag), () => {});
      await restore();
      assert.deepEqual(pending, [expectedPending], `restartRequired=${restartRequired}`);
    }

    // Codex 内皮肤页：实时清理成功且无需重启时不展示「重启 Codex」按钮；需重启时展示。
    const root = { isConnected: true, innerHTML: "", closest: () => null, querySelector: () => null };
    let restoreReply: Record<string, unknown> = {
      status: "ok",
      restartRequired: false,
      message: "已恢复 Codex 原始外观。",
      moduleInstalled: true,
      enabled: false,
      paused: false,
      themes: [],
    };
    const skinApi = new Function("codexPlusDreamSkinPlatform", "postJson", "escapeHtml", "root", `
      ${page}
      codexPlusSkinState.root = root;
      return { load: codexPlusSkinLoad, restore: codexPlusSkinRestore, activate: codexPlusSkinActivate, state: codexPlusSkinState };
    `)(
      "macos",
      async (_route: string, payload: Record<string, unknown>) => (
        payload.action === "restore"
          ? restoreReply
          : { status: "ok", moduleInstalled: true, enabled: true, paused: false, themes: [] }
      ),
      String,
      root,
    );
    await skinApi.load();
    await skinApi.restore();
    assert.equal(skinApi.state.pendingRestart, false, "无需重启时 pendingRestart 应为 false");
    assert.ok(!root.innerHTML.includes('data-skin-action="restart"'), "无需重启时不应渲染重启按钮");

    restoreReply = {
      status: "ok",
      restartRequired: true,
      message: "外观配置已恢复，重启 Codex 后完整生效。",
      moduleInstalled: true,
      enabled: false,
      paused: false,
      themes: [],
    };
    await skinApi.restore();
    assert.equal(skinApi.state.pendingRestart, true, "需要重启时 pendingRestart 应为 true");
    assert.ok(root.innerHTML.includes('data-skin-action="restart"'), "需要重启时应渲染重启按钮");
  });

  it("no longer opens the asset protocol now that skin images are shown inside Codex", async () => {
    const raw = await readFile(new URL("../src-tauri/tauri.conf.json", import.meta.url), "utf8");
    const config = JSON.parse(raw);
    const cargo = await readFile(new URL("../src-tauri/Cargo.toml", import.meta.url), "utf8");

    assert.equal(config.app?.security?.assetProtocol, undefined);
    assert.doesNotMatch(cargo, /protocol-asset/);
  });

  it("supports in-place builtin edit, rename, delete, restore and empty list in Codex skin page (#3888)", async () => {
    const builtinTheme = {
      key: "builtin",
      id: "dream-neutral",
      name: "Dream Skin",
      kind: "builtin",
      builtin: true,
      active: true,
      modified: false,
      hasPreview: false,
    };
    const root = { isConnected: true, innerHTML: "", closest: () => null, querySelector: () => null };
    const calls: Array<[string, Record<string, unknown>]> = [];
    let overview: Record<string, unknown> = {
      status: "ok",
      moduleInstalled: true,
      enabled: false,
      paused: false,
      builtinHidden: false,
      themes: [builtinTheme],
    };
    const bridge = async (route: string, payload: Record<string, unknown>) => {
      calls.push([route, payload]);
      if (payload.action === "load") {
        return { status: "ok", config: { id: "dream-neutral", name: "Dream Skin", tagline: "orig" }, builtin: true };
      }
      if (payload.action === "save") {
        overview = {
          ...overview,
          builtinHidden: true,
          themes: [{
            key: "stored:dream-skin",
            id: "dream-skin",
            name: (payload.config as { name: string }).name,
            kind: "stored",
            builtin: false,
            active: true,
            modified: true,
            hasPreview: true,
          }],
        };
        return { ...overview, savedId: "dream-skin", savedKey: "stored:dream-skin" };
      }
      if (payload.action === "delete") {
        overview = { ...overview, builtinHidden: true, themes: [] };
        return overview;
      }
      if (payload.action === "restoreBuiltin") {
        overview = { ...overview, builtinHidden: false, themes: [builtinTheme] };
        return overview;
      }
      if (payload.action === "activate") {
        overview = { ...overview, enabled: true };
        return overview;
      }
      return overview;
    };
    const ask = async ({ options }: { options: Array<{ value: string }> }) => ({ value: options[0].value, text: "我的皮肤" });
    const api = new Function("codexPlusDreamSkinPlatform", "postJson", "escapeHtml", "codexPlusAsk", "root", `
      ${page}
      codexPlusSkinState.root = root;
      return {
        state: codexPlusSkinState,
        load: codexPlusSkinLoad,
        edit: codexPlusSkinEdit,
        save: codexPlusSkinSave,
        rename: codexPlusSkinRename,
        del: codexPlusSkinDelete,
        restoreBuiltin: codexPlusSkinRestoreBuiltin,
        render: codexPlusSkinRender,
      };
    `)("macos", bridge, String, ask, root);

    // 初始未启用皮肤：内置标签应为「内置」（非「模板」），应显示编辑、重命名、删除，不显示「恢复内置主题」。
    await api.load();
    assert.ok(root.innerHTML.includes('<span class="codex-plus-skin-badge">内置</span>'));
    assert.ok(!root.innerHTML.includes('<span class="codex-plus-skin-badge">模板</span>'));
    assert.ok(root.innerHTML.includes('data-skin-action="rename" data-key="builtin"'));
    assert.ok(root.innerHTML.includes('data-skin-action="delete" data-key="builtin"'));
    assert.ok(!root.innerHTML.includes('data-skin-action="restore-builtin"'));

    // 编辑内置主题：名称保持原样「Dream Skin」（不再改成「副本」），取消编辑什么都不变。
    await api.edit(builtinTheme);
    assert.equal(api.state.editing.config.name, "Dream Skin");
    assert.equal(api.state.editing.dirty, false);
    assert.ok(!root.innerHTML.includes("Dream Skin 副本"));

    // 保存并应用：发送 replaceBuiltin: true，并用后端返回的 savedKey 激活。
    await api.save(true);
    const saveCall = calls.find(([, p]) => p.action === "save")![1];
    assert.equal(saveCall.replaceBuiltin, true);
    assert.equal((saveCall.config as { name: string }).name, "Dream Skin");
    const activateCall = calls.find(([, p]) => p.action === "activate")![1];
    assert.equal(activateCall.key, "stored:dream-skin");
    assert.ok(root.innerHTML.includes('data-skin-action="restore-builtin"'));

    // 启用且正在使用内置主题时：不显示删除按钮。
    overview = { status: "ok", moduleInstalled: true, enabled: true, paused: false, builtinHidden: false, themes: [builtinTheme] };
    await api.load();
    assert.ok(!root.innerHTML.includes('data-skin-action="delete" data-key="builtin"'));
    assert.ok(root.innerHTML.includes('data-skin-action="rename" data-key="builtin"'));

    // 删除后列表为空且出现「恢复内置主题」；点恢复后内置项回来且按钮消失。
    overview = { status: "ok", moduleInstalled: true, enabled: false, paused: false, builtinHidden: false, themes: [builtinTheme] };
    await api.load();
    await api.del(builtinTheme);
    assert.ok(root.innerHTML.includes("主题库是空的。"));
    assert.ok(root.innerHTML.includes('data-skin-action="restore-builtin"'));
    await api.restoreBuiltin();
    assert.ok(root.innerHTML.includes("Dream Skin"));
    assert.ok(!root.innerHTML.includes('data-skin-action="restore-builtin"'));
  });

  it("clears upstream sidebar mode-switch ::after dot across all affected skin engines (#3888)", async () => {
    const compat = await readFile(new URL("dream-skin-native-shell-compat.css", inject), "utf8");
    for (const rootSelector of [
      'html[data-dream-skin="active"]',
      "html.codex-dream-skin",
      "html.codex-glass-vision-skin",
    ]) {
      assert.ok(
        compat.includes(`${rootSelector} aside.app-shell-left-panel button[aria-label^="切换模式"]::after`),
        `missing mode-switch ::after override for ${rootSelector}`,
      );
    }
    assert.match(compat, /button\[aria-label\^="切换模式"\]::after\s*\{[^}]*content:\s*none\s*!important/s);
  });

  it("Codex skin status banner supports manual dismiss and auto-hides non-restart ok notices (#3904)", async (t) => {
    t.mock.timers.enable({ apis: ["setTimeout"] });
    const root = { isConnected: true, innerHTML: "", closest: () => null, querySelector: () => null };
    let nextReply: Record<string, unknown> = {
      status: "ok",
      restartRequired: false,
      message: "已恢复 Codex 原始外观。",
      moduleInstalled: true,
      enabled: false,
      paused: false,
      themes: [],
    };
    class FakeElement {
      disabled = false;
      dataset: Record<string, string>;
      constructor(dataset: Record<string, string>) {
        this.dataset = dataset;
      }
      closest(selector: string) {
        return selector === "[data-skin-action]" ? this : null;
      }
    }
    const api = new Function("codexPlusDreamSkinPlatform", "postJson", "escapeHtml", "Element", "root", `
      ${page}
      codexPlusSkinState.root = root;
      return {
        state: codexPlusSkinState,
        load: codexPlusSkinLoad,
        restore: codexPlusSkinRestore,
        restoreBuiltin: codexPlusSkinRestoreBuiltin,
        handleClick: codexPlusSkinHandleClick,
      };
    `)(
      "macos",
      async (_route: string, payload: Record<string, unknown>) => (
        payload.action === "overview"
          ? { status: "ok", moduleInstalled: true, enabled: true, paused: false, themes: [] }
          : nextReply
      ),
      String,
      FakeElement,
      root,
    );
    const clickDismiss = () => api.handleClick({
      isTrusted: true,
      target: new FakeElement({ skinAction: "dismiss-status" }),
    });

    await api.load();

    // 非重启的 ok 提示：应带关闭按钮，2.5 秒内仍显示、2.5 秒后自动隐藏。
    await api.restore();
    assert.ok(root.innerHTML.includes("已恢复 Codex 原始外观。"));
    assert.ok(root.innerHTML.includes('data-skin-action="dismiss-status"'), "状态提示条应提供关闭按钮");
    assert.ok(root.innerHTML.includes('aria-label="关闭提示"'));
    t.mock.timers.tick(2400);
    assert.equal(api.state.status, "已恢复 Codex 原始外观。", "未到 2.5 秒时提示不应提前消失");
    t.mock.timers.tick(100);
    assert.equal(api.state.status, "", "非重启的 ok 提示应在 2.5 秒后自动清除");
    assert.ok(!root.innerHTML.includes("codex-plus-skin-banner"), "自动清除后不应再渲染提示条");

    // 点击关闭按钮应立刻清除提示条。
    nextReply = {
      status: "ok",
      message: "内置主题已恢复。",
      moduleInstalled: true,
      enabled: false,
      paused: false,
      themes: [],
    };
    await api.restoreBuiltin();
    assert.ok(root.innerHTML.includes("内置主题已恢复。"));
    assert.ok(root.innerHTML.includes('data-skin-action="dismiss-status"'));
    await clickDismiss();
    assert.equal(api.state.status, "", "点击关闭按钮后应清空 status");
    assert.ok(!root.innerHTML.includes("codex-plus-skin-banner"), "点击关闭按钮后提示条应立即隐藏");

    // 需要重启的提示不应自动消失，但允许用户手动关闭。
    nextReply = {
      status: "ok",
      restartRequired: true,
      message: "外观配置已恢复，重启 Codex 后完整生效。",
      moduleInstalled: true,
      enabled: false,
      paused: false,
      themes: [],
    };
    await api.restore();
    assert.equal(api.state.pendingRestart, true);
    t.mock.timers.tick(10000);
    assert.equal(api.state.pendingRestart, true, "待重启提示不应自动消失");
    assert.ok(root.innerHTML.includes('data-skin-action="restart"'));
    assert.ok(root.innerHTML.includes('data-skin-action="dismiss-status"'));
    await clickDismiss();
    assert.equal(api.state.pendingRestart, false, "手动关闭待重启提示后应清除待重启提示条");
    assert.ok(!root.innerHTML.includes("codex-plus-skin-banner"));

    // 错误提示不应自动消失，但可手动关闭。
    nextReply = { status: "failed", message: "恢复失败" };
    await api.restore();
    assert.equal(api.state.tone, "error");
    t.mock.timers.tick(10000);
    assert.equal(api.state.status, "恢复失败", "错误提示不应自动消失");
    await clickDismiss();
    assert.equal(api.state.status, "");
    assert.ok(!root.innerHTML.includes("codex-plus-skin-banner"));
  });
});
