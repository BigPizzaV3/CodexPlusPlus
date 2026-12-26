import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { beforeEach, describe, it } from "node:test";
import { escapeLayerCount, handleEscapeKey, pushEscapeLayer, resetEscapeLayers } from "./escape-layer.ts";

/** 模拟一次按键：记下有没有被吞掉。 */
function press(key: string, extra: { isComposing?: boolean; keyCode?: number } = {}) {
  const event = {
    key,
    ...extra,
    prevented: false,
    stopped: false,
    preventDefault() {
      this.prevented = true;
    },
    stopImmediatePropagation() {
      this.stopped = true;
    },
  };
  const handled = handleEscapeKey(event);
  return { handled, prevented: event.prevented, stopped: event.stopped };
}

describe("Esc 栈：一次 Esc 只关最上面那层", () => {
  beforeEach(() => resetEscapeLayers());

  it("外层弹窗 + 内层下拉：第一次 Esc 只关下拉，第二次才关弹窗", () => {
    const closed: string[] = [];
    const releaseDialog = pushEscapeLayer(() => closed.push("dialog"));
    const releaseSelect = pushEscapeLayer(() => {
      closed.push("select");
      releaseSelect();
    });
    const first = press("Escape");
    assert.deepEqual(closed, ["select"]);
    assert.equal(first.handled, true);
    assert.equal(first.prevented, true);
    assert.equal(first.stopped, true, "吞掉这次按键，其它监听（如管理页抽屉）收不到");
    press("Escape");
    assert.deepEqual(closed, ["select", "dialog"]);
    releaseDialog();
    assert.equal(escapeLayerCount(), 0);
  });

  it("三层（添加流程 → 导入 → 确认框）逐层关闭", () => {
    const closed: string[] = [];
    const layers = ["catalog", "import", "confirm"].map((name) => {
      const release = pushEscapeLayer(() => {
        closed.push(name);
        release();
      });
      return release;
    });
    press("Escape");
    press("Escape");
    press("Escape");
    assert.deepEqual(closed, ["confirm", "import", "catalog"]);
    assert.equal(layers.length, 3);
    assert.equal(escapeLayerCount(), 0);
  });

  it("没有弹层、不是 Esc、输入法组字时都不处理也不吞掉", () => {
    assert.deepEqual(press("Escape"), { handled: false, prevented: false, stopped: false });
    let closed = 0;
    pushEscapeLayer(() => {
      closed += 1;
    });
    assert.equal(press("Enter").handled, false);
    assert.equal(press("Escape", { isComposing: true }).handled, false);
    assert.equal(press("Escape", { keyCode: 229 }).handled, false);
    assert.equal(closed, 0);
  });

  it("注销中间一层不影响顺序；重复注销没有副作用", () => {
    const closed: string[] = [];
    pushEscapeLayer(() => closed.push("a"));
    const releaseB = pushEscapeLayer(() => closed.push("b"));
    pushEscapeLayer(() => closed.push("c"));
    releaseB();
    releaseB();
    assert.equal(escapeLayerCount(), 2);
    press("Escape");
    assert.deepEqual(closed, ["c"]);
  });
});

const read = (name: string) => readFileSync(new URL(`./${name}`, import.meta.url), "utf8");

describe("网关的弹窗、弹层都走 Esc 栈", () => {
  it("不再各自在 document / window 上监听 Esc", () => {
    for (const name of ["GatewayPage.tsx", "GatewayAgents.tsx", "GatewayProviders.tsx", "ProviderExtrasDialog.tsx", "ProviderFormDialog.tsx", "ProviderModelsDialog.tsx", "app-dialog.tsx", "use-popover-layer.ts"]) {
      const source = read(name);
      assert.doesNotMatch(source, /addEventListener\("keydown"/, name);
      assert.doesNotMatch(source, /querySelector\("\.gw-portal\.gw-popover"\)/, name);
      assert.match(source, /useEscapeLayer\(|useModalShell(<[^>]+>)?\(/, name);
    }
  });

  it("每个弹窗都登记一层：组编辑器、模型列表、价格、表单（含勾选列表）、导入、目录、接入弹窗、验证码、确认框、下拉、浮层", () => {
    // useModalShell 里登记 Esc 层（见 use-modal-shell.ts）。
    assert.match(read("use-modal-shell.ts"), /useEscapeLayer\(active, /);
    assert.match(read("GatewayPage.tsx"), /useModalShell<HTMLFormElement>\(\{ onClose: onCancel, dirty,/, "GroupEditor");
    const agents = read("GatewayAgents.tsx");
    assert.match(agents, /useModalShell<HTMLDivElement>\(\{ onClose, labelledBy: titleId \}\)/, "AgentConnectDialog");
    assert.match(agents, /useEscapeLayer\(open, onClose\)/, "Floating");
    const providers = read("GatewayProviders.tsx");
    assert.equal(providers.match(/useModalShell<HTMLDivElement>\(\{ onClose, labelledBy: titleId \}\)/g)?.length, 3, "ProviderCatalog + ImportDialog + PasteAuthJsonDialog");
    assert.match(providers, /useModalShell<HTMLDivElement>\(\{ onClose: onCancel, labelledBy: titleId, dismissOnBackdrop: false \}\)/, "DeviceCodeDialog");
    // 供应商的编辑弹窗走 useModalShell（Esc 栈 + 焦点圈 + 改过先确认），每个弹窗都登记一层。
    const extras = read("ProviderExtrasDialog.tsx");
    assert.equal(extras.match(/useModalShell<HTMLFormElement>\(\{ onClose: onCancel, dirty, labelledBy: titleId \}\)/g)?.length, 3, "价格 / 代理、限速、访问令牌");
    for (const name of ["ProviderModelsDialog.tsx", "ProviderWindowsDialog.tsx", "ProviderFormDialog.tsx"]) {
      assert.match(read(name), /useModalShell<HTMLFormElement>\(\{ onClose: onCancel, dirty, labelledBy: titleId \}\)/, name);
    }
    assert.match(read("ProviderReasoningDialog.tsx"), /useModalShell<HTMLFormElement>\(\{\s*onClose: onCancel,\s*dirty: metadata !== \(entry\.modelMetadata \?\? ""\),/);
    assert.match(read("ProviderTestDialog.tsx"), /useModalShell<HTMLFormElement>\(\{ onClose: close, labelledBy: titleId \}\)/);
    const form = read("ProviderFormDialog.tsx");
    assert.match(form, /useEscapeLayer\(true, \(\) => setPicker\(null\)\)/);
    assert.match(read("app-dialog.tsx"), /useEscapeLayer\(true, cancel\)/);
    assert.match(read("use-popover-layer.ts"), /useEscapeLayer\(open, /);
  });

  it("hook 只按 active 登记，回调换新不会把外层挪到栈顶", () => {
    const hook = read("use-escape-layer.ts");
    assert.match(hook, /handler\.current = onEscape/);
    assert.match(hook, /\}, \[active\]\);/);
    assert.match(read("escape-layer.ts"), /addEventListener\("keydown", [^\n]*, true\)/, "window 捕获阶段，先于其它监听");
  });
});
