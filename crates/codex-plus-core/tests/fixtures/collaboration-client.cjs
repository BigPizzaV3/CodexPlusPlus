// 无网络的进程夹具。只接收测试提示词，不启动、登录或读取任何真实客户端。
const assert = require("node:assert/strict");
const { readFileSync, readdirSync } = require("node:fs");
const { FIXTURE_MODE: mode, FIXTURE_PROVIDER: provider } = process.env;
const emit = (event) => process.stdout.write(JSON.stringify(event) + "\n");
const resume = ["resume", "mismatch", "missing-id"].includes(mode);
const id = mode === "missing-id" ? undefined : mode === "mismatch" ? "another-session" : "fixture-root";
const model = mode === "start" ? [] : ["--model", "my model"];
assert.equal(readFileSync(0, "utf8"), process.env.FIXTURE_PROMPT);
assert.equal(process.env.OPENAI_API_KEY, undefined);
assert.equal(process.env.ANTHROPIC_AUTH_TOKEN, undefined);

if (mode === "question") {
  assert.equal(process.env.CODEBUDDY_API_KEY, undefined);
  assert.equal(process.env.CODEBUDDY_AUTH_TOKEN, undefined);
  assert.equal(process.env.TRAE_BASE_URL, undefined);
  assert.deepEqual(readdirSync(process.cwd()), []);
  assert.match(process.cwd(), /codex-plus-question-[a-f0-9-]+$/);
}

if (provider === "workbuddy") {
  assert.deepEqual(process.argv.slice(2), [
    "-p", ...model, "--output-format", "stream-json", "--verbose",
    "--permission-mode", "plan", "--strict-mcp-config", "--tools", "",
    ...(resume ? ["--resume", "fixture-root"] : []),
    ...(mode === "question" ? ["--max-turns", "1"] : []),
  ]);
  emit({ type: "system", subtype: "init", session_id: id });
  emit({ type: "result", parent_tool_use_id: "tool-1", session_id: "child", subtype: "success", result: "子任务" });
  emit({ type: "system", subtype: "usage_update", session_id: id, usage: { input_tokens: 1 } });
  if (mode !== "truncated") {
    emit({ type: "result", session_id: id, subtype: "success", is_error: mode === "denied", message: "private-diagnostic", result: "根会话答案" });
  }
} else {
  assert.equal(provider, "trae");
  assert.deepEqual(process.argv.slice(2), [
    ...model, "--sandbox", "read-only", "exec", "--json", "--skip-git-repo-check",
    ...(resume ? ["resume", "fixture-root"] : []),
    ...(mode === "question" ? ["--ephemeral"] : []), "-",
  ]);
  emit({ type: "thread.started", thread_id: id });
  emit({ type: "turn.started" });
  emit({ type: "item.completed", item: { type: "agent_message", text: "根会话答案" } });
  emit({ type: "item.completed", item: { type: "command_execution", text: "工具输出" } });
  if (mode === "denied") emit({ type: "turn.failed", error: { message: "private-diagnostic" } });
  else if (mode !== "truncated") emit({ type: "turn.completed" });
}
if (mode === "nonzero") {
  process.stderr.write("login failed: private-diagnostic\n");
  process.exitCode = 2;
}
