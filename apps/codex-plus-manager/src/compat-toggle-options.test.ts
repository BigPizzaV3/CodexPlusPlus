import assert from "node:assert/strict";
import test from "node:test";
import { COMPAT_TOGGLE_OPTIONS, visibleCompatToggleOptions } from "./compat-toggle-options.ts";

test("Chat Completions 供应商显示大图压缩和上游 Zstd 请求体压缩", () => {
  assert.deepEqual(
    visibleCompatToggleOptions("chatCompletions").map((option) => option.key),
    ["imageCompress", "zstdRequestCompression"],
  );
});

test("Responses 供应商显示全部兼容开关", () => {
  assert.deepEqual(
    visibleCompatToggleOptions("responses").map((option) => option.key),
    COMPAT_TOGGLE_OPTIONS.map((option) => option.key),
  );
});

test("Anthropic Messages / Gemini 只显示通用传输开关（Zstd），不显示 Responses 专属兼容开关", () => {
  assert.deepEqual(visibleCompatToggleOptions("anthropicMessages").map((option) => option.key), ["zstdRequestCompression"]);
  assert.deepEqual(visibleCompatToggleOptions("gemini").map((option) => option.key), ["zstdRequestCompression"]);
});

test("不传协议时保持旧行为，返回全部开关", () => {
  assert.deepEqual(
    visibleCompatToggleOptions(undefined).map((option) => option.key),
    COMPAT_TOGGLE_OPTIONS.map((option) => option.key),
  );
});
