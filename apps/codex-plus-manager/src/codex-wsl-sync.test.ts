import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { lastSyncText, syncErrorOf, wslDistroOptions, type WslSyncStatus } from "./codex-wsl-sync-model.ts";

test("发行版下拉：第一项是默认发行版，已保存但没列出的发行版保留", () => {
  assert.deepEqual(
    wslDistroOptions(["Ubuntu", "Debian"], "").map((option) => option.value),
    ["", "Ubuntu", "Debian"],
  );
  assert.equal(wslDistroOptions([], "").at(0)?.label.text, "默认发行版");
  assert.deepEqual(
    wslDistroOptions(["Ubuntu"], "Arch").map((option) => option.value),
    ["", "Ubuntu", "Arch"],
  );
  assert.deepEqual(wslDistroOptions(["Ubuntu"], "Ubuntu").map((option) => option.value), ["", "Ubuntu"]);
});

test("上次同步的说明：没同步过 / 成功 / 失败", () => {
  const time = () => "12:00";
  assert.equal(lastSyncText(null, time).text, "还没有同步过");
  assert.deepEqual(
    lastSyncText({ ok: true, atMs: 1, report: { distro: "Ubuntu", linuxHome: "/home/me/.codex", configChanged: true, filesWritten: [], warnings: [] } }, time),
    { text: "{0} 已同步到 {1} 的 {2}", args: ["12:00", "Ubuntu", "/home/me/.codex"] },
  );
  assert.deepEqual(lastSyncText({ ok: false, atMs: 1, error: "访问不到" }, time), {
    text: "{0} 同步失败：{1}",
    args: ["12:00", "访问不到"],
  });
});

test("这次同步失败时显示错误", () => {
  const base: WslSyncStatus = { supported: true, enabled: true, distro: "", distros: [], target: null, last: null };
  assert.equal(syncErrorOf(base), "");
  assert.equal(syncErrorOf({ ...base, sync: { ok: false, error: "wsl.exe 不可用" } }), "wsl.exe 不可用");
});

test("开关默认关、只在 Windows 的 Codex 设置里出现，并走 codex_wsl_sync_request", () => {
  const settings = readFileSync(new URL("./SettingsScreens.tsx", import.meta.url), "utf8");
  assert.match(settings, /enhancementPlatform === "windows" \? <CodexWslSyncSection \/> : null/);
  const section = readFileSync(new URL("./CodexWslSyncSection.tsx", import.meta.url), "utf8");
  assert.match(section, /invoke<WslSyncStatus>\("codex_wsl_sync_request"/);
  const lib = readFileSync(new URL("../src-tauri/src/lib.rs", import.meta.url), "utf8");
  assert.match(lib, /codex_wsl_sync_commands::codex_wsl_sync_request/);
});
