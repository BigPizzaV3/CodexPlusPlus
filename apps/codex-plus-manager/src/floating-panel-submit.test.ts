import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";
import vm from "node:vm";

const read = (name: string) => readFile(new URL(`../../../assets/inject/floating-panel/${name}.js`, import.meta.url), "utf8");
const [context, generation, lifecycle, views] = await Promise.all([
  read("runtime/answer-context"), read("stepwise/generation"), read("runtime/lifecycle"), read("core/views"),
]);
const source = [
  context.slice(context.indexOf("  function contextSnapshot("), context.indexOf("  function resolveActiveThreadRoot(")),
  generation,
  views.slice(views.indexOf("  function attachNextEvents("), views.indexOf("  function clearPromptInteractionTimers(")),
  lifecycle.slice(lifecycle.indexOf("  function stopRuntime("), lifecycle.indexOf("  function activateRuntime(")),
].join("\n");

function fixture() {
  class Element {}
  class TextArea extends Element {
    value = "草稿";
    connected = true;
    focus() {}
    dispatchEvent() {}
  }
  const root = Object.assign(new Element(), {
    pane: "left", thread: "A", input: new TextArea(), markers: ["A"],
    querySelectorAll() { return this.markers.map(id => ({ getAttribute: () => id })); },
  });
  const state = {
    runtimeActive: true, runtimeGeneration: 1, stepwiseEpoch: 1,
    activeContext: { paneKey: "left", sessionId: "A", generation: 1, assistantMessageId: "answer" },
    promptContext: { paneKey: "left", sessionId: "A", generation: 1, assistantMessageId: "answer", runtimeGeneration: 1 },
  };
  const timers = new Map<number, () => void>();
  let nextTimer = 0;
  const clicks: TextArea[] = [];
  const noop = () => {};
  const runtime = vm.createContext({
    state, Element, HTMLElement: Element, HTMLInputElement: TextArea, HTMLTextAreaElement: TextArea,
    InputEvent: class {}, Event: class {},
    isCurrentRuntime: (generation: number) => state.runtimeActive && generation === state.runtimeGeneration,
    stepwiseEnabled: () => true, threadRoots: () => [root],
    stablePaneKeyForRoot: () => root.pane, sessionIdForRoot: () => root.thread,
    composerCandidates: () => [root.input], mainComposerCandidate: (inputs: TextArea[]) => inputs[0],
    composerBusy: () => true, nearbySubmitButton: (input: TextArea) => ({ click: () => clicks.push(input) }),
    normalizeText: (text: string) => text.trim(), pushDiagnostic: noop, rectSummary: noop, buttonLabel: noop,
    disabledButton: () => false, iconPathData: () => "",
    document: { contains: (input: TextArea) => input.connected, querySelectorAll: () => [], getElementById: noop },
    window: {
      setTimeout(fn: () => void) { timers.set(++nextTimer, fn); return nextTimer; },
      clearTimeout: (timer: number) => timers.delete(timer), removeEventListener: noop,
    },
    SUBMIT_RETRY_DELAY_MS: 50, SUBMIT_RETRY_LIMIT: 5, STYLE_ID: "fixture",
    cancelViewAnimation: noop, cancelSourceCueAnimation: noop, cancelMorphAnimations: noop, removeContextTracking: noop,
    onResize: noop, clearPromptInteractionTimers: noop, clearStepwisePayloadMarks: noop, outlineClearMarks: noop,
  });
  vm.runInContext(source, runtime);
  return { state, root, runtime, clicks, timers };
}

test("悬浮球旧建议不能填入同窗格的新会话", () => {
  const { root, runtime, clicks } = fixture();
  root.thread = "B";
  assert.equal(runtime.fillComposer("建议 A", true), false);
  assert.equal(root.input.value, "草稿");
  assert.deepEqual(clicks, []);
});

test("悬浮球重试逐次验证会话、窗格、原文和运行代际，停止清理提交定时器", () => {
  for (const step of ["same", "session", "pane", "stopped", "text", "switched", "epoch", "replaced", "conflict"]) {
    const { root, state, runtime, clicks, timers } = fixture();
    assert.equal(runtime.fillComposer("建议 A", true), true);
    const [retry] = timers.values();
    assert.equal(timers.size, 1);
    if (step === "session") root.thread = "B";
    if (step === "pane") root.pane = "right";
    if (step === "text") root.input.value = "已继续输入";
    if (step === "stopped") {
      runtime.stopRuntime();
      assert.equal(timers.size, 0);
    }
    if (step === "epoch") state.stepwiseEpoch++;
    if (step === "conflict") root.markers.push("B");
    if (step === "switched") {
      state.activeContext.sessionId = state.promptContext.sessionId = root.thread = "B";
      root.input.connected = false;
    }
    if (step === "replaced") runtime.fillComposer("建议 A", false);
    runtime.composerBusy = () => false;
    retry();
    assert.deepEqual(clicks, step === "same" ? [root.input] : [], step);
  }
});

test("单击延迟期间换会话、换建议或重绘按钮时，旧按钮不能触发新建议", () => {
  for (const step of ["same", "changed", "switched", "detached"]) {
    const { state, runtime, timers } = fixture();
    const events = new Map<string, (event: { detail: number }) => void>();
    const button = {
      isConnected: true, dataset: { index: "0" },
      addEventListener(name: string, handler: (event: { detail: number }) => void) { events.set(name, handler); },
    };
    const prompts = [{ prompt: "建议 A" }];
    Object.assign(state, { prompts, panel: { querySelectorAll: () => [button] } });
    let selected = 0;
    Object.assign(runtime, {
      PROMPT_CLICK_DELAY_MS: 100, schedulePromptPreview() {}, cancelScheduledPromptPreview() {},
      showPromptPreview() {}, promptClickSubmits: () => true, selectPrompt: () => { selected++; },
    });
    runtime.attachNextEvents();
    events.get("click")!({ detail: 1 });
    if (step === "changed") prompts[0].prompt = "建议 B";
    if (step === "switched") state.activeContext.sessionId = state.promptContext.sessionId = "B";
    if (step === "detached") button.isConnected = false;
    const [run] = timers.values();
    run();
    assert.equal(selected, step === "same" ? 1 : 0, step);
  }
});
