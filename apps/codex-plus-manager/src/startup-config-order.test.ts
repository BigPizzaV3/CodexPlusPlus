import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";

const commands = readFileSync(new URL("../src-tauri/src/commands.rs", import.meta.url), "utf8");
const gateway = readFileSync(new URL("../src-tauri/src/gateway_commands.rs", import.meta.url), "utf8");
const lib = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");

test("自动启动先恢复网关和供应商配置，再读取或启动 Codex", () => {
  const start = commands.indexOf("gateway_commands::start_from_saved_state_without_lock();");
  const sync = commands.indexOf("sync_active_relay_to_home(", start);
  const resume = commands.indexOf("codex_plus_launcher::resume_if_running(options.clone())", sync);
  const launch = commands.indexOf("codex_plus_launcher::start(options.clone())", resume);
  assert.ok(start >= 0 && sync > start && resume > sync && launch > resume);
  assert.match(commands.slice(commands.lastIndexOf("with_relay_switch_lock(||", start), launch), /with_relay_switch_lock\(\|\|/);
});

test("网关启动后台任务使用同一把 live 配置锁", () => {
  assert.match(gateway, /\.spawn\(\|\| crate::commands::with_relay_switch_lock\(start_from_saved_state_inner\)\)/);
  assert.match(gateway, /pub\(crate\) fn start_from_saved_state_without_lock\(\)/);
  assert.match(lib, /if !start_codex \{\s+gateway_commands::start_from_saved_state_in_background\(\);/s);
});
