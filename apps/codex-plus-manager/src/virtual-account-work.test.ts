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
