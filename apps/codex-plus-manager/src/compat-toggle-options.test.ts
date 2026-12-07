import assert from "node:assert/strict";
import test from "node:test";
import { COMPAT_TOGGLE_OPTIONS, visibleCompatToggleOptions } from "./compat-toggle-options.ts";

test("Chat Completions 供应商只显示大图压缩（后端同样支持）", () => {
  assert.deepEqual(visibleCompatToggleOptions("chatCompletions").map((option) => option.key), ["imageCompress"]);
});

test("Responses 供应商显示全部兼容开关", () => {
  assert.deepEqual(
    visibleCompatToggleOptions("responses").map((option) => option.key),
    COMPAT_TOGGLE_OPTIONS.map((option) => option.key),
  );
});

test("Anthropic Messages / Gemini 不显示 Responses 专属兼容开关", () => {
  assert.equal(visibleCompatToggleOptions("anthropicMessages").length, 0);
  assert.equal(visibleCompatToggleOptions("gemini").length, 0);
});

test("不传协议时保持旧行为，返回全部开关", () => {
  assert.deepEqual(
    visibleCompatToggleOptions(undefined).map((option) => option.key),
    COMPAT_TOGGLE_OPTIONS.map((option) => option.key),
  );
});
