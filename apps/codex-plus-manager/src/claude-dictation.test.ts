// Claude 语音输入：跨语言契约回归。
//
// 这条链路横跨四个文件，任何一处改名都会让功能"静默失效"（按钮在、点了没反应）：
//   页面 page-dictation.js ↔ 主进程 hook.js（binding 名、回投函数名）
//   hook.js ↔ launcher.rs（听写凭据文件路径与状态目录名）
//   claude_localization.rs 的 ASSETS（脚本没登记就不会被装进副本）
// 所以这里逐条钉住，而不是只测有没有这段代码。
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import test from "node:test";
import vm from "node:vm";

const root = path.resolve(import.meta.dirname, "../../..");
const read = (relative: string) => readFileSync(path.join(root, relative), "utf8");

const hook = read("assets/claude-localization/hook.js");
const page = read("assets/claude-localization/page-dictation.js");
const launcher = read("crates/codex-plus-core/src/launcher.rs");
const paths = read("crates/codex-plus-core/src/paths.rs");
const localization = read("crates/codex-plus-core/src/claude_localization.rs");

function literal(source: string, pattern: RegExp, label: string): string {
  const match = source.match(pattern);
  assert.ok(match, `找不到${label}`);
  return match[1];
}

const nextTick = () => new Promise<void>(resolve => setImmediate(resolve));

function recordingFixture() {
  const timers = new Map<number, { delay: number; fn: () => void }>();
  let timer = 0;
  let request = "";
  const writes: string[] = [];
  const copies: string[] = [];
  const permissions: Array<(stream: unknown) => void> = [];
  const recorders: Recorder[] = [];
  class Recorder {
    static isTypeSupported() { return true; }
    static fail = false;
    active = false;
    listeners: Record<string, (event?: object) => void> = {};
    constructor() { recorders.push(this); }
    addEventListener(name: string, handler: () => void) { this.listeners[name] = handler; }
    start() {
      if (Recorder.fail) throw new Error("start failed");
      this.active = true;
    }
    stop() {
      this.active = false;
      this.listeners.dataavailable?.({ data: new Blob(["fixture"]) });
      this.listeners.stop?.();
    }
  }
  class Notice {
    children: Notice[] = [];
    listeners: Record<string, () => void> = {};
    style = {};
    selected = false;
    select() { this.selected = true; }
    setAttribute() {}
    remove() {}
    append(...children: Notice[]) { this.children.push(...children); }
    replaceChild(field: Notice, button: Notice) { this.children[this.children.indexOf(button)] = field; }
    addEventListener(event: string, fn: () => void) { this.listeners[event] = fn; }
  }
  let current: ReturnType<typeof editor>;
  const document = {
    querySelectorAll: () => [current], activeElement: null as unknown,
    execCommand(_method: string, _ui: boolean, text: string) { writes.push(text); return true; },
    addEventListener() {}, createElement: () => new Notice(), body: { appendChild() {} },
  };
  function editor(id: string) {
    return {
      isConnected: true,
      getBoundingClientRect: () => ({ width: 500, height: 30 }),
      closest: (selector: string) => selector.includes("data-conversation-id") && id ? { dataset: { conversationId: id } } : null,
      focus() { document.activeElement = this; },
    };
  }
  const context = vm.createContext({
    window: {
      __claudeCnDictationCall(payload: string) { request = JSON.parse(payload).id; },
      addEventListener() {},
    },
    location: { hostname: "localhost", protocol: "app:", href: "app://localhost/chat/a" },
    document, Blob, MediaRecorder: Recorder,
    FileReader: class { result = "fixture"; onload?: () => void; readAsDataURL() { this.onload?.(); } },
    navigator: {
      mediaDevices: { getUserMedia: () => new Promise(resolve => permissions.push(resolve)) },
      clipboard: { writeText: async (text: string) => { copies.push(text); } },
    },
    setInterval() {},
    setTimeout(fn: () => void, delay: number) { timers.set(++timer, { delay, fn }); return timer; },
    clearTimeout: (id: number) => timers.delete(id),
  });
  const source = page.replace("return 'ok';", "window.fixture = { state, callHost, onButtonClick, cancelRecording }; return 'ok';");
  assert.equal(vm.runInContext(source, context), "ok");
  timers.clear();
  const { state, callHost, onButtonClick, cancelRecording } = context.window.fixture;
  const mount = (id: string) => {
    if (current) current.isConnected = false;
    current = editor(id);
    state.editor = current;
  };
  mount("A");
  return {
    state, context, permissions, recorders, writes, copies, timers, Recorder,
    callHost, click: onButtonClick, cancel: cancelRecording, mount,
    grant() {
      const track = { stopped: 0, stop() { this.stopped++; } };
      permissions.shift()!({ getTracks: () => [track] });
      return track;
    },
    deliver() {
      assert.ok(request);
      context.window.__claudeCnDictationDeliver(request, { ok: true, text: "文本 A" });
    },
    fire(delay: number) {
      const entry = [...timers].find(([, task]) => task.delay === delay);
      if (!entry) return false;
      timers.delete(entry[0]);
      entry[1].fn();
      return true;
    },
  };
}

test("权限未返回时连点只录一次，停止时立即锁定状态并释放轨道", async () => {
  const f = recordingFixture();
  f.click();
  f.click();
  assert.equal(f.state.phase, "requesting");
  assert.equal(f.permissions.length, 1);
  const track = f.grant();
  await nextTick();
  assert.equal(f.recorders.length, 1);
  assert.equal(f.recorders[0].active, true);
  f.click();
  f.click();
  assert.equal(f.state.phase, "transcribing");
  await nextTick();
  f.deliver();
  await nextTick();
  assert.equal(track.stopped, 1);
  assert.equal(f.recorders[0].active, false);
  assert.equal(f.state.phase, "idle");
  assert.deepEqual(f.writes, ["文本 A"]);
  assert.equal(f.timers.size, 0);
});

test("录音取消后迟到的流与启动失败的流均被释放", async () => {
  const f = recordingFixture();
  f.click();
  f.cancel();
  f.click();
  const stale = f.grant();
  await nextTick();
  assert.equal(stale.stopped, 1);
  assert.equal(f.state.phase, "requesting");
  f.Recorder.fail = true;
  const failed = f.grant();
  await nextTick();
  assert.equal(failed.stopped, 1);
  assert.equal(f.state.phase, "idle");
  assert.equal(f.state.stream, null);
  assert.equal(f.state.recorder, null);
});

test("回投时只重绑同一会话，换会话或无法确认时结果可手动复制", async () => {
  for (const change of ["same", "route", "marker", "unknown"]) {
    const f = recordingFixture();
    if (change === "unknown") f.mount("");
    f.click();
    f.grant();
    await nextTick();
    f.click();
    await nextTick();
    if (change === "route") f.context.location.href = "app://localhost/chat/b";
    if (change === "marker") f.mount("B");
    if (change === "unknown") f.mount("");
    if (change === "same") f.mount("A");
    f.deliver();
    await nextTick();
    assert.equal(f.state.phase, "idle");
    assert.deepEqual(f.writes, change === "same" ? ["文本 A"] : []);
    assert.deepEqual(f.copies, []);
    if (change !== "same") {
      await f.state.notice.children[0].listeners.click();
      assert.deepEqual(f.copies, ["文本 A"]);
    }
  }
});

test("桥接缺失最多重试 20 次，总超时覆盖等待 binding 的时间", async () => {
  for (const deadline of [false, true]) {
    const f = recordingFixture();
    delete f.context.window.__claudeCnDictationCall;
    const pending = f.callHost({ action: "transcribe" });
    if (deadline) {
      assert.ok(f.fire(180000));
    } else {
      for (let i = 0; i < 20; i++) assert.ok(f.fire(150));
      assert.equal(f.fire(150), false);
    }
    await assert.rejects(pending, deadline ? /没有响应/ : /未就绪/);
    assert.equal(Object.keys(f.state.pending).length, 0);
    assert.equal(f.timers.size, 0);
  }
});

test("回投前桥接超时或取消后，迟到结果也不会写入输入框", async () => {
  for (const cancel of [false, true]) {
    const f = recordingFixture();
    f.click();
    f.grant();
    await nextTick();
    f.click();
    await nextTick();
    if (cancel) f.cancel();
    else assert.ok(f.fire(180000));
    await nextTick();
    f.deliver();
    await nextTick();
    assert.equal(f.state.phase, "idle");
    assert.equal(Object.keys(f.state.pending).length, 0);
    assert.equal(f.fire(180000), false);
    assert.deepEqual(f.writes, []);
  }
});

test("剪贴板不可用时，切换会话后主动取回的结果可手动选中复制", async () => {
  const f = recordingFixture();
  f.click();
  f.grant();
  await nextTick();
  f.click();
  await nextTick();
  f.mount("B");
  f.deliver();
  await nextTick();
  delete f.context.navigator.clipboard;
  await f.state.notice.children[0].listeners.click();
  const field = f.state.notice.children[0];
  assert.equal(field.readOnly, true);
  assert.equal(field.value, "文本 A");
  assert.equal(field.selected, true);
  assert.deepEqual(f.writes, []);
});

test("页面脚本调用的 binding 名与主进程注册的一致", () => {
  const binding = literal(hook, /const BINDING = '([^']+)'/, "hook.js 的 BINDING");
  assert.ok(
    page.includes(`window.${binding}`),
    `page-dictation.js 必须调用 window.${binding}`,
  );
  assert.ok(
    hook.includes("addBinding(BINDING, 'dictation')"),
    "hook.js 必须用同一个名字 addBinding，否则 bindingCalled 不会派发",
  );
});

test("结果回投函数名一致", () => {
  const deliver = literal(hook, /globalThis\.(__claudeCnDictationDeliver)/, "hook.js 的回投函数");
  assert.ok(
    new RegExp(`window\\.${deliver}\\s*=`).test(page),
    `page-dictation.js 必须定义 window.${deliver}`,
  );
});

test("听写凭据文件名与状态目录跨语言一致", () => {
  const receipt = literal(
    launcher,
    /const DICTATION_HELPER_RECEIPT: &str = "([^"]+)"/,
    "launcher.rs 的凭据文件名",
  );
  const stateDir = literal(paths, /const APP_STATE_DIR: &str = "([^"]+)"/, "paths.rs 的状态目录");
  assert.ok(
    hook.includes(`'${receipt}'`),
    `hook.js 必须读同一个凭据文件 ${receipt}`,
  );
  assert.ok(
    hook.includes(`'${stateDir}'`),
    `hook.js 的凭据目录必须与 paths.rs 的 ${stateDir} 一致`,
  );
});

test("hook 优先从所在 runtime_dir 的上一级读凭据，跟随被覆盖的状态目录", () => {
  // 状态目录可被 CODEX_PLUS_STATE_DIR 覆盖（本地构建、多开），launcher 的凭据写在那里；
  // 只读家目录时会报「语音服务未运行」。推导前提：runtime_dir = 状态目录/claude-localization。
  assert.ok(
    /fn runtime_dir\(\) -> PathBuf \{\s*crate::paths::default_app_state_dir\(\)\.join\("claude-localization"\)/.test(
      localization,
    ),
    "runtime_dir 必须是状态目录下的一级子目录，hook 才能按上一级找到凭据",
  );
  const first = hook.indexOf("path.join(path.dirname(DIR), RECEIPT_NAME)");
  const fallback = hook.indexOf("path.join(os.homedir(), '.codex-session-delete', RECEIPT_NAME)");
  assert.ok(first >= 0 && fallback > first, "状态目录那份必须排在家目录兜底之前");
});

test("语音脚本被登记进受管副本的资产清单", () => {
  assert.ok(
    localization.includes('"page-dictation.js"'),
    "claude_localization.rs 的 ASSETS 缺少 page-dictation.js，副本里不会有这个文件",
  );
  assert.ok(
    hook.includes("'page-dictation.js'"),
    "hook.js 必须注入 page-dictation.js",
  );
});

test("页面脚本保持幂等，并能自我识别宿主重建", () => {
  assert.ok(
    page.includes("window.__claudeCnDictationInstalled"),
    "重复注入必须直接返回，否则每次补注入都会叠一个入口",
  );
  assert.ok(
    page.includes("new MutationObserver"),
    "宿主是 React 应用，入口被重建后必须自动重挂",
  );
});

test("音频上传字段按白名单收敛，不把页面内容塞进请求头", () => {
  assert.ok(hook.includes("safeFilename"), "文件名必须过滤");
  assert.ok(hook.includes("safeMime"), "MIME 必须过滤");
  assert.ok(
    hook.includes("'X-Codex-Plus-Dictation-Token': receipt.token"),
    "helper 转写需要能力令牌，缺了会 403",
  );
});

test("hook 可能早于 app ready 装载，不能在装载时同步读 session.defaultSession", () => {
  // ready 之前读 defaultSession 会抛错，整条 hook 失败，汉化和语音入口一起消失。
  assert.ok(
    hook.includes(".then(() => allowMicrophone(session.defaultSession, (wc) =>"),
    "麦克风放行必须等 app.whenReady()",
  );
  assert.ok(
    !/^\s*allowMicrophone\(session\.defaultSession\);/m.test(hook),
    "不能在装载时同步调用 allowMicrophone(session.defaultSession)",
  );
});

test("Claude 权限处理器只放行受管页面的麦克风", () => {
  assert.ok(hook.includes("permission === 'media'"), "必须按 Electron 的媒体权限类型判断");
  assert.ok(hook.includes("mediaTypes[0] === 'audio'"), "媒体权限必须限定为音频");
  assert.ok(hook.includes("callback(allowed(wc) && isMicrophonePermission(permission, details))"), "权限请求必须绑定到受管页面并拒绝其他权限");
  assert.ok(hook.includes("return allowed(wc) && isMicrophonePermission(permission, details)"), "权限检查必须绑定到受管页面并拒绝其他权限");
  assert.ok(hook.includes("isDefaultSession(wc) && hostOf(wc.getURL())"), "权限不能授予默认 session 中的任意页面");
  assert.ok(!hook.includes("setPermissionRequestHandler((_wc, _permission, callback) => callback(true))"), "不能无条件允许所有权限请求");
  assert.ok(!hook.includes("setPermissionCheckHandler(() => true)"), "不能无条件允许所有权限检查");
});

test("Claude 听写桥在解码和收响应前后都有大小上限", () => {
  assert.ok(hook.includes("MAX_DICTATION_AUDIO_BASE64_CHARS"), "base64 输入必须在解码前限制");
  assert.ok(hook.includes("encoded.length > MAX_DICTATION_AUDIO_BASE64_CHARS"), "base64 输入必须在解码前拒绝超限数据");
  assert.ok(hook.includes("audio.length > MAX_DICTATION_AUDIO_BYTES"), "解码后的音频仍必须复核大小");
  assert.ok(hook.includes("MAX_DICTATION_RESPONSE_BYTES"), "听写响应必须有大小上限");
  assert.ok(hook.includes("response.destroy()"), "响应超限后必须停止读取");
  assert.ok(hook.includes("serialized.length > MAX_DICTATION_CALL_CHARS"), "JSON 桥接消息必须在解析前限制");
  assert.ok(page.includes("MAX_RECORD_BYTES") && page.includes("blob.size > MAX_RECORD_BYTES"), "页面侧必须避免把超大录音交给解码器");
});

test("Claude 扩展 binding 在 JSON 解析前和响应读取时都有大小上限", () => {
  assert.ok(hook.includes("EXT_MAX_CALL_CHARS"), "扩展 binding 消息必须在 JSON.parse 前限长");
  assert.ok(hook.includes("serialized.length > EXT_MAX_CALL_CHARS"), "扩展 binding 消息超过上限时必须丢弃");
  assert.ok(hook.includes("response.destroy()") && hook.includes("后台返回的内容太大"), "扩展响应超限后必须停止读取");
  assert.ok(!hook.includes("request.destroy(new Error('后台返回的内容太大'))"), "响应超限时不能只销毁已经结束的请求对象");
});

test("Claude binding 在导航离开受管页面后失效并清理持久注入", () => {
  assert.ok(hook.includes("const isTrustedPage = (wc)"), "binding 回调必须重新检查当前页面是否受管");
  assert.ok(hook.includes("if (!isTrustedPage(wc)) return;"), "听写和扩展调用必须拒绝外部页面");
  assert.ok(hook.includes("Runtime.removeBinding"), "离开受管页面时必须移除 CDP binding");
  assert.ok(hook.includes("Page.removeScriptToEvaluateOnNewDocument"), "离开受管页面时必须移除持久脚本");
  assert.ok(hook.includes("else clearArm(wc, 'navigation away')"), "导航到外部 host 时必须撤销页面能力");
  assert.ok(hook.includes("did-navigate"), "重定向到外部 host 时也必须再次检查导航结果");
});

test("Code 与 Cowork 两套发送键都要认得", () => {
  // 两套界面的发送键 testid 与文案完全不同：Code 是 code-prompt-send /「发送」，
  // Cowork 是 chat-input-send /「开始任务」。少认一套，入口就会掉到编辑器容器的末尾。
  assert.ok(page.includes("code-prompt-send"), "缺少 Code 模式的发送键 testid");
  assert.ok(page.includes("chat-input-send"), "缺少 Cowork 模式的发送键 testid");
  assert.ok(page.includes("开始任务"), "Cowork 的发送键标签是「开始任务」，兜底匹配必须覆盖");
  // Code 模式空闲且输入框为空时不渲染发送键，只剩右侧动作区空壳；不认它，入口会掉到左下角。
  assert.ok(
    page.includes("code-prompt-trailing-controls") && page.includes("code-prompt-send-cell"),
    "空输入框时没有发送键，必须按常驻的 trailing-controls / send-cell 定位",
  );
  assert.ok(
    page.includes("setInterval(schedule"),
    "模式切换后 composer 会被整块重建，需要低频兜底重挂",
  );
});

test("语音输入开关关闭时不注入入口、也不注册调用通道", () => {
  // 管理器的「Claude 增强 → 语音输入」把开关写进环境变量，注入器再交给 hook。
  assert.ok(
    hook.includes("__claudeCnVoiceInput === false"),
    "hook 必须按开关决定是否注入 page-dictation.js",
  );
  assert.ok(
    hook.includes("if (DICTATION)") && hook.includes("Runtime.addBinding"),
    "关掉时不应注册 CDP binding，页面里不该出现可调用的全局函数",
  );
  const injector = read("assets/claude-localization/inject-cn.js");
  assert.ok(
    injector.includes("CODEX_PLUS_CLAUDE_VOICE_INPUT"),
    "注入器必须读取管理器传来的开关",
  );
  const localization = read("crates/codex-plus-core/src/claude_localization.rs");
  assert.ok(
    localization.includes("CODEX_PLUS_CLAUDE_VOICE_INPUT"),
    "启动脚本的环境变量名两端必须一致",
  );
});

test("界面汉化是独立开关，不跟副本准备绑定", () => {
  // 汉化与语音输入一样是可独立关闭的增强项；副本只是它们共同的前置条件。
  assert.ok(
    hook.includes("__claudeCnLocalization === false") && hook.includes("SHIM = ''"),
    "hook 必须能按开关整体跳过中文界面注入",
  );
  const injector = read("assets/claude-localization/inject-cn.js");
  assert.ok(
    injector.includes("CODEX_PLUS_CLAUDE_LOCALIZATION"),
    "注入器必须读取汉化开关",
  );
  const localization = read("crates/codex-plus-core/src/claude_localization.rs");
  assert.ok(
    localization.includes("CODEX_PLUS_CLAUDE_LOCALIZATION"),
    "启动脚本的环境变量名两端必须一致",
  );
  assert.ok(
    localization.includes("pub fn set_localization"),
    "必须有独立写汉化开关的入口",
  );
  const settings = read("crates/codex-plus-core/src/settings.rs");
  assert.ok(
    settings.includes('"claudeAppLocalization"'),
    "汉化开关必须持久化在自己的设置字段里",
  );
});
