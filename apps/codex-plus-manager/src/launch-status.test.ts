import assert from "node:assert/strict";
import test from "node:test";

import {
  resolveLaunchStatus,
  launchCompletionNotice,
  classifyCodexExitNotice,
} from "./launch-status.ts";

test("completion notice never reports pending or stale launch as successful", () => {
  for (const snapshot of [null, { status: "starting", message: "starting", started_at_ms: 100 },
    { status: "running", message: "previous", started_at_ms: 99 }]) {
    assert.equal(launchCompletionNotice(snapshot, 100).status, "accepted");
  }
  assert.equal(launchCompletionNotice({ status: "failed", message: "failure", started_at_ms: 101 }, 100).message, "failure");
  assert.equal(launchCompletionNotice({ status: "running", message: "ready", started_at_ms: 101 }, 100).status, "ok");
  assert.equal(launchCompletionNotice({ status: "running_degraded", message: "waiting", started_at_ms: 101 }, 100).status, "accepted");
});

test("launch status ignores a terminal result from an older request", () => {
  assert.equal(
    resolveLaunchStatus(
      { status: "failed", message: "old failure", started_at_ms: 99 },
      100,
    ),
    "stale",
  );
});

test("launch status waits while the current request is starting", () => {
  assert.equal(
    resolveLaunchStatus(
      { status: "starting", message: "starting", started_at_ms: 100 },
      100,
    ),
    "pending",
  );
});

test("launch status accepts ready and degraded launches", () => {
  assert.equal(
    resolveLaunchStatus(
      { status: "running", message: "ready", started_at_ms: 101 },
      100,
    ),
    "success",
  );
  assert.equal(
    resolveLaunchStatus(
      { status: "running_degraded", message: "waiting for bridge", started_at_ms: 102 },
      100,
    ),
    "success",
  );
});

test("launch status surfaces current background failures", () => {
  assert.equal(
    resolveLaunchStatus(
      { status: "failed", message: "port is occupied", started_at_ms: 101 },
      100,
    ),
    "failed",
  );
});

test("降级运行后进程意外退出也提示一次", () => {
  const stopped = { status: "stopped", started_at_ms: 102, message: "stopped" };
  const first = classifyCodexExitNotice("running_degraded", stopped, null, null);
  assert.equal(first.kind, "unexpected_stop");
  assert.equal(classifyCodexExitNotice("running_degraded", stopped, null, first.nextHandledTerminalKey).kind, "none");
  assert.equal(classifyCodexExitNotice("running_degraded", { ...stopped, phase: "user_stopped" }, null, null).kind, "none");
});

test("codex auto-update handover does not trigger unexpected stop notice (#3823)", () => {
  // 场景 1：launcher 已识别退出码 0 + 新版本 Codex 运行并写入 phase = updated_handover
  const handover = classifyCodexExitNotice(
    "running",
    {
      status: "stopped",
      phase: "updated_handover",
      message: "Codex exited cleanly after updating to a new process",
      started_at_ms: 1000,
    },
    {
      codex_app: { status: "running" },
      debugger: { status: "disconnected" },
      codex_unattached: true,
    },
    null,
  );
  assert.equal(handover.kind, "updated_handover");
  assert.ok(handover.nextHandledTerminalKey);

  // 场景 2：旧持久化状态仍写普通 stopped（无 phase），但实时检测到新 Codex 进程正在运行
  const staleStoppedButLiveRunning = classifyCodexExitNotice(
    "running",
    {
      status: "stopped",
      phase: null,
      message: "Codex target is no longer available; launcher stopped.",
      started_at_ms: 1000,
    },
    {
      codex_app: { status: "running" },
      debugger: { status: "disconnected" },
    },
    null,
  );
  assert.equal(staleStoppedButLiveRunning.kind, "updated_handover");

  // 场景 3：真正崩溃（非零退出/进程消失且无替代进程）仍应提示意外停止
  const realCrash = classifyCodexExitNotice(
    "running",
    {
      status: "stopped",
      phase: null,
      message: "Codex target is no longer available; launcher stopped.",
      started_at_ms: 2000,
    },
    {
      codex_app: { status: "stopped" },
      debugger: { status: "disconnected" },
    },
    null,
  );
  assert.equal(realCrash.kind, "unexpected_stop");
  assert.ok(realCrash.nextHandledTerminalKey);

  // 场景 4：同一个旧终态事件即使再次刷新（或后台切回聚焦）也不得重复弹窗
  const duplicateTerminal = classifyCodexExitNotice(
    "running",
    {
      status: "stopped",
      phase: null,
      message: "Codex target is no longer available; launcher stopped.",
      started_at_ms: 2000,
    },
    {
      codex_app: { status: "stopped" },
      debugger: { status: "disconnected" },
    },
    realCrash.nextHandledTerminalKey,
  );
  assert.equal(duplicateTerminal.kind, "none");

  // 场景 5：用户主动停止不弹意外停止提示
  const userStopped = classifyCodexExitNotice(
    "running",
    {
      status: "stopped",
      phase: "user_stopped",
      message: "Codex 已停止。",
      started_at_ms: 3000,
    },
    {
      codex_app: { status: "stopped" },
      debugger: { status: "disconnected" },
    },
    null,
  );
  assert.equal(userStopped.kind, "none");

  // 场景 6：首次水合（prevStatus === null）看到历史终态不弹意外停止提示
  const initialHydration = classifyCodexExitNotice(
    null,
    {
      status: "stopped",
      phase: null,
      message: "Codex target is no longer available; launcher stopped.",
      started_at_ms: 4000,
    },
    {
      codex_app: { status: "stopped" },
      debugger: { status: "disconnected" },
    },
    null,
  );
  assert.equal(initialHydration.kind, "none");
  assert.ok(initialHydration.nextHandledTerminalKey);
});
