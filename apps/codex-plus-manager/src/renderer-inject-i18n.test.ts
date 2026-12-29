import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import { describe, it } from "node:test";
import vm from "node:vm";

const repoRoot = new URL("../../../", import.meta.url);
const preludeUrl = new URL("../../../assets/inject/renderer-inject/00-prelude.js", import.meta.url);
const dictUrl = new URL("../../../assets/inject/renderer-inject/01-i18n-en.generated.js", import.meta.url);
const twDictUrl = new URL("../../../assets/inject/renderer-inject/01-i18n-tw.generated.js", import.meta.url);
const enhancementSettingsUrl = new URL("../../../crates/codex-plus-core/assets/enhancement-settings.json", import.meta.url);

type FakeNode = {
  nodeType: number;
  tagName?: string;
  nodeValue?: string;
  childNodes: FakeNode[];
  attrs: Record<string, string>;
  getAttribute: (name: string) => string | null;
  setAttribute: (name: string, value: string) => void;
};

function makeText(value: string): FakeNode {
  return {
    nodeType: 3,
    nodeValue: value,
    childNodes: [],
    attrs: {},
    getAttribute: () => null,
    setAttribute: () => {},
  };
}

function makeElement(tagName: string, attrs: Record<string, string> = {}, children: FakeNode[] = []): FakeNode {
  const store: Record<string, string> = { ...attrs };
  return {
    nodeType: 1,
    tagName: tagName.toUpperCase(),
    childNodes: children,
    attrs: store,
    getAttribute: (name: string) => (Object.prototype.hasOwnProperty.call(store, name) ? store[name] : null),
    setAttribute: (name: string, value: string) => { store[name] = value; },
  };
}

async function createI18nHarness(initialLang = "", initialUiLanguage = "") {
  const [prelude, dict, twDict] = await Promise.all([
    readFile(preludeUrl, "utf8"),
    readFile(dictUrl, "utf8"),
    readFile(twDictUrl, "utf8"),
  ]);
  const docElement = { lang: initialLang };
  const backendSettings: Record<string, unknown> = { uiLanguage: initialUiLanguage };
  const context = vm.createContext({
    window: {} as Record<string, unknown>,
    globalThis: {} as Record<string, unknown>,
    document: { documentElement: docElement },
    navigator: { language: "zh-CN", userAgent: "test" },
    localStorage: { getItem: () => null, setItem: () => {}, removeItem: () => {} },
    sessionStorage: { getItem: () => null, setItem: () => {}, removeItem: () => {} },
    URL,
    console,
    setTimeout,
    clearTimeout,
    WeakMap,
    Map,
    Set,
    RegExp,
    Array,
    Object,
    String,
    Number,
    Boolean,
    Math,
    JSON,
    Promise,
    Error,
  });
  context.window = context;
  context.globalThis = context;

  // 只抽取 prelude 里的 i18n 相关函数并接上 01-i18n-en.generated.js。
  const startMarker = "  /**\n   * 注入端界面语言判断";
  const startIndex = prelude.indexOf(startMarker);
  assert.ok(startIndex >= 0, "00-prelude.js 必须包含注入端界面语言判断逻辑");
  const i18nEngine = prelude.slice(startIndex);
  const script = `
    let codexPlusBackendSettings = ${JSON.stringify(backendSettings)};
    ${dict}
    ${twDict}
    ${i18nEngine}
    globalThis.__harness = {
      setHtmlLang(v) { document.documentElement.lang = v; },
      setUiLanguage(v) { codexPlusBackendSettings = { ...codexPlusBackendSettings, uiLanguage: v }; },
      codexPlusUiIsEnglish,
      codexPlusUiLanguage,
      codexPlusUiWantsTranslation,
      codexPlusL,
      codexPlusT,
      codexPlusTf,
      codexPlusTranslatePlainText,
      codexPlusTranslateInjectedSubtree,
      codexPlusInjectEnDict,
      codexPlusInjectEnTemplates,
      codexPlusInjectEnPatterns,
      codexPlusInjectTwDict,
      codexPlusInjectTwTemplates,
    };
  `;
  vm.runInContext(script, context);
  return context.__harness as {
    setHtmlLang: (v: string) => void;
    setUiLanguage: (v: string) => void;
    codexPlusUiIsEnglish: () => boolean;
    codexPlusUiLanguage: () => string;
    codexPlusUiWantsTranslation: () => boolean;
    codexPlusL: (zh: string, en?: string) => string;
    codexPlusT: (zh: string) => string;
    codexPlusTf: (key: string, args?: Array<string | number>) => string;
    codexPlusTranslatePlainText: (raw: string) => string;
    codexPlusTranslateInjectedSubtree: (root: FakeNode) => void;
    codexPlusInjectEnDict: Record<string, string>;
    codexPlusInjectEnTemplates: Record<string, string>;
    codexPlusInjectEnPatterns: Array<[RegExp, string]>;
    codexPlusInjectTwDict: Record<string, string>;
    codexPlusInjectTwTemplates: Record<string, string>;
  };
}

describe("renderer-inject i18n", () => {
  it("01-i18n-en.generated.js 与源词典无漂移", () => {
    const output = execFileSync(process.execPath, ["scripts/assemble-inject-i18n.mjs", "--check"], {
      cwd: repoRoot,
      encoding: "utf8",
    });
    assert.match(output, /up to date/);
  });

  it("01-i18n-tw.generated.js 与源词典无漂移", () => {
    const output = execFileSync(process.execPath, ["scripts/assemble-inject-i18n-tw.mjs", "--check"], {
      cwd: repoRoot,
      encoding: "utf8",
    });
    assert.match(output, /up to date/);
  });

  it("语言判定支持 <html lang> 与管理器 uiLanguage 同步，默认走中文", async () => {
    const h = await createI18nHarness("", "");
    assert.equal(h.codexPlusUiIsEnglish(), false);
    assert.equal(h.codexPlusT("保存"), "保存");

    h.setHtmlLang("en-US");
    assert.equal(h.codexPlusUiIsEnglish(), true);
    assert.equal(h.codexPlusT("保存"), "Save");

    h.setHtmlLang("zh-CN");
    assert.equal(h.codexPlusUiIsEnglish(), false);
    assert.equal(h.codexPlusT("保存"), "保存");

    h.setUiLanguage("en");
    assert.equal(h.codexPlusUiIsEnglish(), true);
    assert.equal(h.codexPlusT("保存"), "Save");

    h.setUiLanguage("zh");
    assert.equal(h.codexPlusUiIsEnglish(), false);
    assert.equal(h.codexPlusT("保存"), "保存");
  });

  it("覆盖普通词条、正则动态模板、复合标签与打包 shim", async () => {
    const h = await createI18nHarness("en-US");
    assert.equal(h.codexPlusT("模型白名单解锁"), "Model whitelist unlock");
    assert.equal(h.codexPlusT("请先等待当前回复结束，再应用上下文配置"), "Please wait for the current response to finish before applying the context configuration");
    assert.equal(h.codexPlusT("状态：已启用"), "Status: Enabled");
    assert.equal(h.codexPlusT("模型 · 已保存"), "Model · Saved");

    const missingExt = h.codexPlusT("没有匹配「demo」的拓展。");
    assert.ok(!/[\u4e00-\u9fff]/.test(missingExt), `应已翻译：${missingExt}`);
    assert.ok(missingExt.includes("demo"));

    const updateNotice = h.codexPlusT("有新版本 2.10.0 可更新");
    assert.ok(!/[\u4e00-\u9fff]/.test(updateNotice), `应已翻译：${updateNotice}`);
    assert.ok(updateNotice.includes("2.10.0"));

    assert.equal(typeof (globalThis as Record<string, unknown>).__codexPlusTranslateText, "undefined");
    assert.ok(Object.keys(h.codexPlusInjectEnDict).length > 1500, "合并词典应涵盖一二期全部词条");
    assert.ok(h.codexPlusInjectEnPatterns.length > 200, "模式表应涵盖动态模板与后端消息模式");
  });

  it("供应商页的 Key 临时启停和草稿保存提示能翻成英文", async () => {
    const h = await createI18nHarness("en-US");
    // 43-provider-page.js / 44-provider-gateway.js 运行时实际显示的文本，含状态栏拼上的后半句。
    const samples = [
      "重新启用",
      "重新启用这个 Key",
      "已临时停用该 Key（重启后自动恢复）。",
      "已重新启用该 Key。",
      "已临时停用该 Key（重启后自动恢复）。 已打开的对话下一条请求就用新的共享供应商。",
      "上次提交已保存，后续修改仍待保存。",
      "上次提交已保存，后续修改仍待保存。 新对话立即生效，已打开的对话在下一次发送时切换。",
      "供应商配置已在别处被修改，请核对保留的草稿后再保存。",
    ];
    const untranslated = samples
      .map((text) => [text, h.codexPlusT(text)])
      .filter(([, out]) => /[\u4e00-\u9fff]/.test(out))
      .map(([text, out]) => `${text} => ${out}`);
    assert.deepEqual(untranslated, [], `发现未翻译文案：\n${untranslated.join("\n")}`);
    assert.equal(
      h.codexPlusT("已重新启用该 Key。 已打开的对话下一条请求就用新的共享供应商。"),
      "Key re-enabled. Open chats will use the new shared provider on the next request.",
    );
  });

  it("Hooks 编辑器保存后的状态、跳过原因和 CODEX_HOME 提示能翻成英文", async () => {
    const h = await createI18nHarness("en-US");
    // 96-hooks-editor.js 运行时拼出来的整句：保存结果后面还接着生效说明，提示由两三句拼成。
    const samples = [
      "已保存 C:/Users/me/.codex/hooks.json。新会话立即生效，已打开的会话下一轮生效。",
      "已保存 C:/Users/me/.codex/hooks.json，搬迁了 2 条开关记录。新会话立即生效，已打开的会话下一轮生效。",
      "已保存 C:/Users/me/.codex/hooks.json，信任了 1 条 hook。新会话立即生效，已打开的会话下一轮生效。",
      "已保存 C:/Users/me/.codex/hooks.json，搬迁了 2 条开关记录，信任了 1 条 hook。新会话立即生效，已打开的会话下一轮生效。",
      "已保存 D:/work/app/.codex/hooks.json。这个项目还没被 Codex 信任，hooks 不会加载。",
      "已保存 D:/work/app/.codex/hooks.json，搬迁了 1 条开关记录，信任了 2 条 hook。这个项目还没被 Codex 信任，hooks 不会加载。",
      "文件已经写入。放弃后会丢弃后续编辑，并停止重试尚未完成的配置更新。",
      "内容又有修改，请再次保存",
      "文件已在别处被修改，请重新读取",
      "文件已保存，配置更新未完成。可点“保存”重试：boom",
      "跳过的目录：D:/x（项目目录不存在：D:/x），bad（项目目录为空）",
      "3 条",
      "Codex++ 用户层 hooks.json 里有 3 条 hook，但当前 app-server 一条都看不到（app-server 没有读到这份用户层文件）。 请检查 hook 配置是否合法、app-server 是否加载成功；app-server 若在使用另一份 CODEX_HOME，请直接在它使用的 CODEX_HOME 里配置 hooks。",
      "Codex++ 用户层 hooks.json 里有 3 条 hook，但当前 app-server 一条都看不到。 工作位置为 WSL 时 app-server 使用 WSL 内的 ~/.codex，与 Codex++ 管理的 C:/Users/me/.codex 不是同一份 CODEX_HOME。 可在 WSL 中把 ~/.codex 软链到共享目录（例如 /mnt/<盘>/Codex），或在此工作位置单独配置 hooks。",
    ];
    const untranslated = samples
      .map((text) => [text, h.codexPlusT(text)])
      .filter(([, out]) => /[\u4e00-\u9fff]/.test(out))
      .map(([text, out]) => `${text} => ${out}`);
    assert.deepEqual(untranslated, [], `发现未翻译文案：\n${untranslated.join("\n")}`);
    assert.equal(
      h.codexPlusT("已保存 C:/Users/me/.codex/hooks.json。新会话立即生效，已打开的会话下一轮生效。"),
      "Saved C:/Users/me/.codex/hooks.json. Applies immediately to new chats and on the next turn for open chats.",
    );
  });

  it("本地项目分组、拓展开关和会话导出提示能翻成英文", async () => {
    const h = await createI18nHarness("en-US");
    // 96-daily-ui.js 的按钮文字和 aria，40-backend-settings.js 的开关失败提示，以及导出接口返回的状态。
    const samples = [
      "› 项目分组",
      "⌄ 项目分组",
      "标记 CodexPlusPlus",
      "取消标记 CodexPlusPlus",
      "移动 CodexPlusPlus",
      "› 未分组 (3)",
      "⌄ 未分组 (1)",
      "拓展开关没有保存",
      "未找到可导出的用户或助手消息",
      "未找到对应会话",
      "未找到对应会话的当前分片",
      "未配置本地 Codex 数据库",
      "不支持当前本地存储结构",
      "本地导出仅支持本机会话",
      "读取 rollout 失败：boom",
      "已导出为 Markdown：chat.md",
      "历史不完整，缺少前序分片 base.jsonl，更早的记录未导出。已导出可读取的部分：chat.md",
      "历史不完整，缺少前序分片 base.jsonl，序号 12 之前的记录未导出。已导出可读取的部分：chat.md",
      "历史不完整，缺少前序分片 base.jsonl，更早的记录未导出。",
      "历史不完整，缺少前序分片 base.jsonl，序号 12 之前的记录未导出。",
    ];
    const untranslated = samples
      .map((text) => [text, h.codexPlusT(text)])
      .filter(([, out]) => /[\u4e00-\u9fff]/.test(out))
      .map(([text, out]) => `${text} => ${out}`);
    assert.deepEqual(untranslated, [], `发现未翻译文案：\n${untranslated.join("\n")}`);
    assert.equal(h.codexPlusT("› 项目分组"), "› Project groups");
    assert.equal(h.codexPlusT("取消标记 CodexPlusPlus"), "Unmark CodexPlusPlus");
    assert.equal(h.codexPlusT("› 未分组 (3)"), "› Ungrouped (3)");
    assert.equal(h.codexPlusT("已导出为 Markdown：chat.md"), "Exported as Markdown: chat.md");
  });

  it("微信连接页的保存结果、扫码失败和不可用选项能翻成英文", async () => {
    const h = await createI18nHarness("en-US");
    // 45-weixin-connect-page.js 会直接展示后端返回的提示，菜单里也会拼上不可用或当前值。
    const samples = [
      "已保存，下一条微信消息生效。",
      "已保存重置请求，下一条消息开启新会话，原历史保留。",
      "gpt-5.2 (不可用)",
      "high (当前值)",
      "project-a (不可用)",
      "当前没有待确认的微信二维码。",
      "微信登录二维码已更新，请使用当前二维码。",
      "查询微信扫码状态失败：timeout",
      "生成微信登录二维码失败：timeout",
      "微信已确认登录，但网关未返回完整凭据。",
      "微信登录成功，但读取连接设置失败：io",
      "微信登录成功，但保存连接凭据失败：io",
      "微信登录成功，但连接运行锁已损坏。",
      "微信登录成功，但旧连接退出异常：io",
      "微信登录成功，但启动连接失败：io",
      "获取或检查登录状态失败，请刷新二维码重试。",
      "请先扫码登录微信。",
      "保存微信连接设置失败：io",
      "微信连接正在启动。",
      "启动微信连接失败：io",
      "正在停止微信连接。",
      "微信连接已停止。",
      "已请求停止微信连接，但保存设置失败，下次启动时可能自动连接：io",
      "账号设置尚未保存，请保存后重试",
      "请填写需要重置的微信联系人 ID",
      "保存重置请求失败：io",
      "读取微信连接设置失败：io",
      "无法读取当前工作目录：io",
      "读取微信连接项目失败：io",
      "未知操作：qrStart",
    ];
    const untranslated = samples
      .map((text) => [text, h.codexPlusT(text)])
      .filter(([, out]) => /[\u4e00-\u9fff]/.test(out))
      .map(([text, out]) => `${text} => ${out}`);
    assert.deepEqual(untranslated, [], `发现未翻译文案：\n${untranslated.join("\n")}`);
    assert.equal(h.codexPlusT("已保存，下一条微信消息生效。"), "Saved; takes effect on the next WeChat message.");
    assert.equal(h.codexPlusT("gpt-5.2 (不可用)"), "gpt-5.2 (Unavailable)");
    assert.equal(h.codexPlusT("微信连接正在启动。"), "WeChat connection is starting.");
  });

  it("任务面板的关联会话、草稿冲突和提示文案能翻成英文", async () => {
    const h = await createI18nHarness("en-US");
    // 都是 47-task-board-page.js 运行时实际拼出来的文本。
    const samples = [
      "关联已有会话",
      "关联已有会话 · T-12  Fix login",
      "模糊搜索名称、首条消息或路径，空格分词",
      "会话翻页",
      "正在查找会话…",
      "共 37 条 · 第 2 / 4 页",
      "共 0 条",
      "已关联",
      "点击重试",
      "关联",
      "已选 3 个会话",
      "本地未归档会话 · 可多选",
      "等待新会话发送",
      "取消等待",
      "新对话的输入框里会填好任务内容，你确认后发送。对话开始跑，任务进「进行中」；全部正常跑完后进「待验收」。",
      "解除",
      "解除关联：Fix login",
      "处理草稿",
      "复制文件路径",
      "2 个任务文件超过 1 MiB，请在编辑器中缩短后刷新。",
      "已复制文件路径",
      "任务保存失败，已保留草稿",
      "T-12 的标题已在其他窗口修改",
      "T-12 的正文已在其他窗口修改",
      "输入框中保留了你的草稿。可以复制草稿后取消，或选择要保留的版本。",
      "使用文件内容",
      "保存我的修改",
      "未能打开关联会话，请从当前窗口的侧栏搜索该会话后重试。",
      "新聊天中已有其他草稿，未覆盖。请先保存或清空后重试。",
      "未能确认新聊天的工作目录，请先选择项目再重试：D:/work/web",
      "未能确认新聊天草稿，任务状态未改动。请展开侧栏后重试。",
      "请先处理未保存的任务修改",
      "创建任务草稿失败",
      "3 分钟前",
      "2 小时前",
      "5 天前",
    ];
    const untranslated = samples
      .map((text) => [text, h.codexPlusT(text)])
      .filter(([, out]) => /[\u4e00-\u9fff]/.test(out))
      .map(([text, out]) => `${text} => ${out}`);
    assert.deepEqual(untranslated, [], `发现未翻译文案：\n${untranslated.join("\n")}`);
    assert.equal(h.codexPlusT("共 37 条 · 第 2 / 4 页"), "37 results · Page 2 / 4");
    assert.equal(
      h.codexPlusT("未能确认新聊天的工作目录，请先选择项目再重试：D:/work/web"),
      "Could not verify the working directory for the new chat. Choose a project and try again: D:/work/web",
    );
  });

  it("DOM 子树翻译跳过 code/pre/textarea，并在切回中文时无损还原", async () => {
    const h = await createI18nHarness("en-US");
    const heading = makeText("供应商");
    const buttonText = makeText("保存");
    const codeText = makeText("保持中文代码片段");
    const input = makeElement("input", { placeholder: "搜索拓展", "aria-label": "关闭提示", title: "刷新拓展" });
    const textarea = makeElement("textarea", { placeholder: "搜索名称或说明" }, [makeText("用户草稿中文")]);
    const root = makeElement("div", {}, [
      makeElement("h2", {}, [heading]),
      makeElement("button", {}, [buttonText]),
      makeElement("code", {}, [codeText]),
      input,
      textarea,
    ]);

    h.codexPlusTranslateInjectedSubtree(root);
    assert.equal(heading.nodeValue, "Providers");
    assert.equal(buttonText.nodeValue, "Save");
    assert.equal(codeText.nodeValue, "保持中文代码片段");
    assert.equal(input.getAttribute("placeholder"), "Search extensions");
    assert.equal(input.getAttribute("aria-label"), "Close notification");
    assert.equal(input.getAttribute("title"), "Refresh extensions");
    assert.equal(textarea.childNodes[0].nodeValue, "用户草稿中文");

    // 切回中文，无需重新渲染即应恢复原中文
    h.setHtmlLang("zh-CN");
    h.codexPlusTranslateInjectedSubtree(root);
    assert.equal(heading.nodeValue, "供应商");
    assert.equal(buttonText.nodeValue, "保存");
    assert.equal(input.getAttribute("placeholder"), "搜索拓展");
    assert.equal(input.getAttribute("aria-label"), "关闭提示");
    assert.equal(input.getAttribute("title"), "刷新拓展");
  });

  it("enhancement-settings.json 里的全部设置分组、标题、说明与输入框文案均能翻成英文", async () => {
    const h = await createI18nHarness("en-US");
    const catalog = JSON.parse(await readFile(enhancementSettingsUrl, "utf8")) as {
      groups: Array<{ title: string; titleEn?: string; description?: string; descriptionEn?: string }>;
      items: Array<{
        title: string;
        titleEn?: string;
        description?: string;
        descriptionEn?: string;
        descriptionWhenEnhancementsOn?: string;
        descriptionWhenEnhancementsOnEn?: string;
        codexInputs?: Array<{ label: string; labelEn?: string; hint?: string; hintEn?: string }>;
      }>;
    };
    const untranslated: string[] = [];
    const check = (label: string, text?: string, catalogEn?: string) => {
      if (!text || !/[\u4e00-\u9fff]/.test(text)) return;
      const out = catalogEn || h.codexPlusT(text);
      if (/[\u4e00-\u9fff]/.test(out)) untranslated.push(`${label}: ${text} => ${out}`);
    };
    for (const g of catalog.groups) {
      check("group.title", g.title, g.titleEn);
      check("group.description", g.description, g.descriptionEn);
    }
    for (const item of catalog.items) {
      check("item.title", item.title, item.titleEn);
      check("item.description", item.description, item.descriptionEn);
      check("item.descriptionWhenEnhancementsOn", item.descriptionWhenEnhancementsOn, item.descriptionWhenEnhancementsOnEn);
      for (const inp of item.codexInputs ?? []) {
        check("input.label", inp.label, inp.labelEn);
        check("input.hint", inp.hint, inp.hintEn);
      }
    }
    assert.deepEqual(untranslated, [], `发现未翻译设置项：\n${untranslated.join("\n")}`);
  });

  it("繁体中文界面：uiLanguage 或 <html lang> 切到繁中词典转换，codexPlusL 三态各就各位", async () => {
    const h = await createI18nHarness("", "");
    assert.equal(h.codexPlusUiLanguage(), "zh");
    assert.equal(h.codexPlusUiWantsTranslation(), false);
    assert.equal(h.codexPlusT("供应商"), "供应商");

    h.setHtmlLang("zh-TW");
    assert.equal(h.codexPlusUiLanguage(), "zh-tw");
    assert.equal(h.codexPlusUiWantsTranslation(), true);
    assert.equal(h.codexPlusUiIsEnglish(), false);
    assert.equal(h.codexPlusT("供应商"), "供應商");
    assert.equal(h.codexPlusT("设置未保存"), "設定未儲存");
    assert.equal(h.codexPlusT("正在加载…"), "正在載入…");
    // 词典走 s2twp：台湾地区用语一并转换（保存→儲存）；未收录的条目回退原文。
    assert.equal(h.codexPlusT("保存"), "儲存");
    assert.equal(h.codexPlusT("本轮结束后自动保存为普通会话"), "本輪結束後自動儲存為一般對話");
    assert.equal(h.codexPlusT("解锁入口偏好"), "解鎖入口偏好");
    assert.equal(h.codexPlusT("新對話"), "新對話");

    h.setHtmlLang("zh-Hant");
    assert.equal(h.codexPlusUiLanguage(), "zh-tw");

    // 管理器显式选繁中时优先于宿主 lang。
    h.setHtmlLang("zh-CN");
    h.setUiLanguage("zh-TW");
    assert.equal(h.codexPlusUiLanguage(), "zh-tw");

    // codexPlusL 三态：英文用英文参数，繁中走词典，简中用原文。
    assert.equal(h.codexPlusL("5 小时", "5h"), "5 小時");
    assert.equal(h.codexPlusL("每周", "Week"), "每週");
    h.setUiLanguage("en");
    assert.equal(h.codexPlusL("5 小时", "5h"), "5h");
    h.setUiLanguage("zh");
    assert.equal(h.codexPlusL("5 小时", "5h"), "5 小时");

    // 切回简中：原样透传，零翻译。
    h.setUiLanguage("zh-CN");
    assert.equal(h.codexPlusUiLanguage(), "zh");
    assert.equal(h.codexPlusT("供应商"), "供应商");

    // 模板翻译：繁中模式按繁中模板渲染，简中原样。
    h.setUiLanguage("zh-TW");
    assert.equal(h.codexPlusTf("Codex 启动参数：{0}", ["--verbose"]), "Codex 啟動引數：--verbose");
    h.setUiLanguage("zh");
    assert.equal(h.codexPlusTf("Codex 启动参数：{0}", ["--verbose"]), "Codex 启动参数：--verbose");
    assert.ok(Object.keys(h.codexPlusInjectTwDict).length > 2000, "繁中词典应覆盖注入页词条与兜底转换");
    assert.ok(Object.keys(h.codexPlusInjectTwTemplates).length > 300, "繁中模板应覆盖注入页动态文案");
  });

  it("英文切到繁中时，简繁同形的词和未命中的词恢复原文", async () => {
    const h = await createI18nHarness("en-US");
    const label = makeText("模型");
    const root = makeElement("button", { title: "取消", "aria-label": "保存" }, [label]);
    h.codexPlusTranslateInjectedSubtree(root);
    assert.equal(label.nodeValue, "Model");
    assert.equal(root.getAttribute("title"), "Cancel");
    assert.equal(root.getAttribute("aria-label"), "Save");
    delete h.codexPlusInjectTwDict["保存"];
    h.setHtmlLang("zh-TW");
    h.codexPlusTranslateInjectedSubtree(root);
    assert.equal(label.nodeValue, "模型");
    assert.equal(root.getAttribute("title"), "取消");
    assert.equal(root.getAttribute("aria-label"), "保存");
    h.setHtmlLang("en-US");
    h.codexPlusTranslateInjectedSubtree(root);
    assert.equal(label.nodeValue, "Model");
    assert.equal(root.getAttribute("aria-label"), "Save");
  });

  it("重绘复用原节点时不把新状态覆盖为旧文案", async () => {
    const h = await createI18nHarness("en-US");
    const label = makeText("供应商");
    const root = makeElement("button", { title: "保存" }, [label]);
    h.codexPlusTranslateInjectedSubtree(root);
    label.nodeValue = "GPT-5";
    root.setAttribute("title", "API");
    for (const lang of ["en-US", "zh-TW", "zh-CN"]) {
      h.setHtmlLang(lang);
      h.codexPlusTranslateInjectedSubtree(root);
      assert.equal(label.nodeValue, "GPT-5");
      assert.equal(root.getAttribute("title"), "API");
    }
  });

  it("DOM 子树翻译在繁中模式下生效，繁中→英文→简中切换无损", async () => {
    const h = await createI18nHarness("zh-TW");
    const heading = makeText("供应商");
    const buttonText = makeText("设置未保存");
    const codeText = makeText("保持中文代码片段");
    const input = makeElement("input", { placeholder: "搜索拓展", "aria-label": "关闭提示" });
    const root = makeElement("div", {}, [
      makeElement("h2", {}, [heading]),
      makeElement("button", {}, [buttonText]),
      makeElement("code", {}, [codeText]),
      input,
    ]);

    h.codexPlusTranslateInjectedSubtree(root);
    assert.equal(heading.nodeValue, "供應商");
    assert.equal(buttonText.nodeValue, "設定未儲存");
    assert.equal(codeText.nodeValue, "保持中文代码片段");
    // s2twp 把「搜索」转成「搜尋」，术语覆盖再把「拓展」换成「擴充套件」，词典命中即改写。
    assert.equal(input.getAttribute("placeholder"), "搜尋擴充套件");
    assert.equal(input.getAttribute("aria-label"), "關閉提示");

    // 繁中输出也含汉字：切英文时必须从记录的简中原文重翻，不能拿繁中产物当新源文。
    h.setHtmlLang("en-US");
    h.codexPlusTranslateInjectedSubtree(root);
    assert.equal(heading.nodeValue, "Providers");
    assert.equal(input.getAttribute("aria-label"), "Close notification");

    // 切回简中：无损还原。
    h.setHtmlLang("zh-CN");
    h.codexPlusTranslateInjectedSubtree(root);
    assert.equal(heading.nodeValue, "供应商");
    assert.equal(buttonText.nodeValue, "设置未保存");
    assert.equal(input.getAttribute("placeholder"), "搜索拓展");
    assert.equal(input.getAttribute("aria-label"), "关闭提示");
  });

  it("微信附件回传说明标题支持英文与繁体中文", async () => {
    const h = await createI18nHarness("zh-CN");
    assert.equal(h.codexPlusT("微信附件回传说明"), "微信附件回传说明");
    h.setUiLanguage("en");
    assert.equal(h.codexPlusT("微信附件回传说明"), "WeChat attachment delivery instructions");
    h.setUiLanguage("zh-TW");
    assert.equal(h.codexPlusT("微信附件回传说明"), "微信附件回傳說明");
  });

  it("登录身份状态与解锁更多入口文案在英文与繁中词典均已覆盖 (#3904)", async () => {
    const h = await createI18nHarness("zh-CN");
    const keys = [
      "纯 API（已解锁更多入口）",
      "当前用的是官方登录或内置 OpenAI 供应商，模型请求要用真实登录；切到 API Key 供应商或本地服务后才能解锁更多入口",
      "当前 auth 仍有登录凭据",
      "当前 auth 与显式选择不一致",
      "当前连接尚未切换到所选登录身份，请重新应用",
      "Codex 本地服务连接未启用；登录选择已保存，接入后再应用",
      "Codex 配置已由其他工具接管；请先恢复本地服务连接",
      "WSL 连接不使用官方登录身份；当前选择无法在此连接生效",
      "当前直连配置不支持所选登录状态；请先调整连接身份",
      "开启后可打开代码审查、图像、资料库等入口，模型仍走所选供应商。需要从 Codex++ 启动 Codex。",
      "解锁入口偏好",
      "已恢复原来的登录身份",
    ];
    for (const key of keys) {
      h.setUiLanguage("en");
      const en = h.codexPlusT(key);
      assert.notEqual(en, key, `英文词典缺少：${key}`);
      assert.doesNotMatch(en, /virtual account/i, `英文不应残留 virtual account：${en}`);
      h.setUiLanguage("zh-TW");
      const tw = h.codexPlusT(key);
      assert.notEqual(tw, key, `繁中词典缺少：${key}`);
      assert.doesNotMatch(tw, /虛擬帳號/, `繁中不应残留虛擬帳號：${tw}`);
    }
  });
});
