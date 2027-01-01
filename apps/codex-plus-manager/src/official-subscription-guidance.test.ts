import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const page = readFileSync(new URL("./CodexConnectionMode.tsx", import.meta.url), "utf8");
const en = readFileSync(new URL("./i18n-en.ts", import.meta.url), "utf8");
const tw = readFileSync(new URL("./i18n-zh-tw.ts", import.meta.url), "utf8");

test("官方 ChatGPT 订阅展示使用提示并覆盖高风险操作", () => {
  const title = "官方 ChatGPT 订阅使用提示";
  const detail = "请仅使用你有权使用的 ChatGPT 账号并遵守 OpenAI 使用条款。不要共享 refresh_token，也不要通过多账号自动切换、逐请求轮换或重置额度规避官方限制；额度和接口可能随时变化，出现限制时请停止相关操作。";
  assert.match(page, /activeOfficialDirect \|\| entries\.some\(\(entry\) => entry\.account === "chatgpt"\)/);
  assert.ok(page.includes(`t("${title}")`));
  assert.ok(page.includes(`t("${detail}")`));
  assert.ok(en.includes(`"${title}"`) && en.includes(`"${detail}"`));
  assert.ok(tw.includes(`"${title}"`) && tw.includes(`"${detail}"`));
});
