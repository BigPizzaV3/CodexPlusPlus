// 虚拟账号下收起「聊天」入口（35-virtual-account-work.js）：只对虚拟账号生效，靠组件属性认按钮，不看文字。
import assert from "node:assert/strict";
import fs from "node:fs";
import { describe, it } from "node:test";
import vm from "node:vm";

const source = fs.readFileSync(new URL("../../../assets/inject/renderer-inject/35-virtual-account-work.js", import.meta.url), "utf8");

const TemporaryChatButton = new Function("props", "return props.active ? props.messages.turnOffTemporaryChat : null");
const OtherButton = new Function("props", "return props.label");

function element(type: unknown, props: Record<string, unknown>) {
  const attributes = new Set<string>();
  return {
    // 真实页面里目标组件在按钮上面好几层。
    __reactFiber$x: { memoizedProps: { type: "button" }, type: "button", return: { memoizedProps: null, type: null, return: { memoizedProps: props, type, return: null } } },
    attributes,
    setAttribute: (name: string) => attributes.add(name),
  };
}

function harness({ active = true, buttons = [] as any[], groups = [] as any[] } = {}) {
  const root = new Set<string>();
  const observers: { target: unknown; run: () => void }[] = [];
  const state = { active };
  const context = vm.createContext({
    codexPlusStatsigVirtualAccountWorkLocalActive: () => state.active,
    runScanStep: (step: () => void) => step(),
    MutationObserver: class {
      run: () => void;
      constructor(run: () => void) { this.run = run; }
      observe(target: unknown) { observers.push({ target, run: this.run }); }
    },
    document: {
      documentElement: { toggleAttribute: (name: string, on: boolean) => (on ? root.add(name) : root.delete(name)) },
      querySelectorAll: (selector: string) => (selector.includes("button[aria-label]") ? buttons : groups),
    },
  });
  vm.runInContext(`${source}\nglobalThis.keep = codexPlusKeepVirtualAccountInWork;`, context);
  return { keep: context.keep as () => void, root, observers, state };
}

describe("虚拟账号固定用「工作」", () => {
  it("停在「聊天」时换回「工作」，之后每次被切走都换回来", () => {
    const props = { value: "chat", onValueChange: (value: string) => { props.value = value; } };
    const page = harness({ groups: [element(OtherButton, props)] });
    page.keep();
    assert.equal(props.value, "work");
    assert.ok(page.root.has("data-codex-plus-virtual-account"));
    page.keep();
    assert.equal(page.observers.length, 1, "同一个切换只盯一次");
    props.value = "chat";
    page.observers[0].run();
    assert.equal(props.value, "work");
  });

  it("收起「临时聊天」按钮，快捷键进去也退出来；旁边的按钮不动", () => {
    let closed = 0;
    const props = { active: false, onClick: () => { closed += 1; props.active = false; } };
    const temporary = element(TemporaryChatButton, props);
    const other = element(OtherButton, { active: true, onClick: () => assert.fail("不该点别的按钮") });
    const page = harness({ buttons: [other, temporary] });
    page.keep();
    assert.ok(temporary.attributes.has("data-codex-plus-temporary-chat"));
    assert.equal(other.attributes.size, 0);
    assert.equal(closed, 0, "没进临时聊天就不点");
    props.active = true;
    page.observers[0].run();
    assert.equal(closed, 1);
  });

  it("真实账号或关掉解锁后不动任何东西，标记也撤掉", () => {
    const props = { value: "chat", onValueChange: () => assert.fail("不该切换") };
    const temporary = element(TemporaryChatButton, { active: true, onClick: () => assert.fail("不该点击") });
    const page = harness({ active: false, buttons: [temporary], groups: [element(OtherButton, props)] });
    page.root.add("data-codex-plus-virtual-account");
    page.keep();
    assert.equal(page.root.size, 0);
    assert.equal(temporary.attributes.size, 0);
  });

  it("认不出组件时不报错也不乱点", () => {
    const page = harness({ buttons: [{}], groups: [{}, element(OtherButton, { value: "其它", onValueChange: () => assert.fail("不该切换") })] });
    page.keep();
  });
});

describe("托管登录态拦截原生退出登录并引导切换账号", () => {
  function logoutHarness({
    virtualActive = false,
    backendSettings = {} as Record<string, unknown>,
  } = {}) {
    const docListeners = new Map<string, Set<(event: any) => void>>();
    const winListeners = new Map<string, Set<(event: any) => void>>();
    const bodyChildren: any[] = [];
    const opened: string[] = [];
    const diagnostics: Array<{ event: string; detail: any }> = [];
    const makeOverlayNode = () => {
      const attrs = new Map<string, string>();
      const nodeListeners = new Map<string, Array<(event: any) => void>>();
      const node: any = {
        className: "",
        innerHTML: "",
        attrs,
        setAttribute: (k: string, v: string) => attrs.set(k, v),
        getAttribute: (k: string) => attrs.get(k) ?? null,
        addEventListener: (type: string, fn: (event: any) => void) => {
          const list = nodeListeners.get(type) ?? [];
          list.push(fn);
          nodeListeners.set(type, list);
        },
        dispatchClick: (target: any) => {
          const event = { target, preventDefault() {}, stopPropagation() {} };
          for (const fn of nodeListeners.get("click") ?? []) fn(event);
        },
        querySelector: () => ({ focus() {} }),
        remove: () => {
          const idx = bodyChildren.indexOf(node);
          if (idx >= 0) bodyChildren.splice(idx, 1);
        },
      };
      return node;
    };
    const host: any = {
      addEventListener: (type: string, fn: (event: any) => void) => {
        if (!winListeners.has(type)) winListeners.set(type, new Set());
        winListeners.get(type)!.add(fn);
      },
      removeEventListener: (type: string, fn: (event: any) => void) => {
        winListeners.get(type)?.delete(fn);
      },
    };
    const context = vm.createContext({
      window: host,
      codexPlusStatsigVirtualAccountWorkLocalActive: () => virtualActive,
      codexPlusBackendSettings: backendSettings,
      openCodexPlusProviderPage: () => { opened.push("provider"); },
      sendCodexPlusDiagnostic: (event: string, detail: any) => { diagnostics.push({ event, detail }); },
      runScanStep: (step: () => void) => step(),
      MutationObserver: class { observe() {} disconnect() {} },
      setTimeout: () => 0,
      document: {
        documentElement: { toggleAttribute() {} },
        body: { appendChild: (node: any) => { bodyChildren.push(node); } },
        createElement: () => makeOverlayNode(),
        querySelector: () => null,
        querySelectorAll: (selector: string) =>
          selector.includes("builtin-managed-logout-guide") ? [...bodyChildren] : [],
        addEventListener: (type: string, fn: (event: any) => void) => {
          if (!docListeners.has(type)) docListeners.set(type, new Set());
          docListeners.get(type)!.add(fn);
        },
        removeEventListener: (type: string, fn: (event: any) => void) => {
          docListeners.get(type)?.delete(fn);
        },
      },
    });
    vm.runInContext(
      `${source}\nglobalThis.api = { mode: codexPlusManagedLoginMode, intercept: codexPlusInterceptManagedLogout };`,
      context,
    );
    const clickControl = (label: string, { insideExt = false, ariaLabel = "", testId = "" } = {}) => {
      const control: any = {
        textContent: label,
        innerText: label,
        getAttribute: (name: string) => (name === "aria-label" ? ariaLabel : name === "data-testid" ? testId : null),
        closest: (selector: string) => {
          if (selector.includes("data-codex-plus-ext")) return insideExt ? control : null;
          if (selector.includes("button")) return control;
          return null;
        },
      };
      let prevented = false;
      let stopped = false;
      const event = {
        target: control,
        preventDefault: () => { prevented = true; },
        stopPropagation: () => { stopped = true; },
        stopImmediatePropagation: () => { stopped = true; },
      };
      for (const fn of docListeners.get("click") ?? []) fn(event);
      return { prevented, stopped };
    };
    const emitBridge = (detail: any) => {
      let prevented = false;
      const event = {
        detail,
        preventDefault: () => { prevented = true; },
        stopPropagation() {},
        stopImmediatePropagation() {},
      };
      for (const fn of winListeners.get("codex-message-from-view") ?? []) fn(event);
      return { prevented };
    };
    return { api: context.api, bodyChildren, opened, diagnostics, clickControl, emitBridge };
  }

  it("虚拟账号（「解锁更多入口」）下拦截原生「退出登录」并支持一键跳转切号", () => {
    const env = logoutHarness({ virtualActive: true });
    const result = env.clickControl("退出登录");
    assert.equal(result.prevented, true);
    assert.equal(result.stopped, true);
    assert.equal(env.bodyChildren.length, 1);
    assert.match(env.bodyChildren[0].innerHTML, /解锁更多入口/);
    assert.match(env.bodyChildren[0].innerHTML, /Codex 登录身份/);
    assert.equal(env.diagnostics[0]?.event, "managed_logout_intercepted");
    assert.equal(env.diagnostics[0]?.detail?.mode, "virtual");

    env.bodyChildren[0].dispatchClick({
      closest: (selector: string) => (selector.includes("data-codex-managed-logout-open") ? {} : null),
    });
    assert.equal(env.bodyChildren.length, 0);
    assert.deepEqual(env.opened, ["provider"]);
  });

  it("显式托管「Codex 登录身份」时同样拦截英文 Log out 并给出指引", () => {
    const env = logoutHarness({
      backendSettings: { nativeAuthSelection: { mode: "account", accountRef: "chatgpt-1" } },
    });
    const result = env.clickControl("Log out");
    assert.equal(result.prevented, true);
    assert.equal(env.bodyChildren.length, 1);
    assert.match(env.bodyChildren[0].innerHTML, /Codex 登录身份/);
    assert.equal(env.diagnostics[0]?.detail?.mode, "managed");
  });

  it("未托管登录态、非登出按钮或 Codex++ 自身按钮均不拦截", () => {
    const unmanaged = logoutHarness();
    assert.equal(unmanaged.clickControl("退出登录").prevented, false);
    assert.equal(unmanaged.bodyChildren.length, 0);

    const managed = logoutHarness({ virtualActive: true });
    assert.equal(managed.clickControl("退出登录说明").prevented, false);
    assert.equal(managed.clickControl("退出登录", { insideExt: true }).prevented, false);
    assert.equal(managed.bodyChildren.length, 0);
  });

  it("托管登录态下通过桥接或 RPC 触发 account/logout 也会弹出切换引导", () => {
    const env = logoutHarness({ virtualActive: true });
    const bridge = env.emitBridge({ type: "mcp-request", request: { id: 1, method: "account/logout" } });
    assert.equal(bridge.prevented, true);
    assert.equal(env.bodyChildren.length, 1);
    assert.equal(env.api.intercept("rpc"), true);
    assert.equal(env.bodyChildren.length, 1, "重复触发应替换而非叠出多个弹窗");
  });
});
