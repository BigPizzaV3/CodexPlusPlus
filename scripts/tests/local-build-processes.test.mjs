import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { test } from "node:test";

// 只执行临时目录里的入口。进程表、信号、LaunchServices 和移动操作全部替身化。
function simulate(context, scenario) {
  const root = mkdtempSync(path.join(tmpdir(), "local builds-"));
  context.after(() => rmSync(root, { recursive: true, force: true }));
  mkdirSync(path.join(root, "scripts"));
  mkdirSync(path.join(root, "dist", "local-build-old", "Codex++.app"), { recursive: true });
  for (const script of ["local-build-processes.mjs", "prune-local-builds.mjs"]) {
    copyFileSync(new URL(`../${script}`, import.meta.url), path.join(root, "scripts", script));
  }
  const source = `
    import cp from "node:child_process";
    import fs from "node:fs";
    import path from "node:path";
    import { syncBuiltinESMExports } from "node:module";
    const scenario = process.env.SCENARIO;
    const dir = path.join(fs.realpathSync("."), "dist", "local-build-old");
    const binary = dir + "/Codex++.app/Contents/MacOS/CodexPlusPlus";
    const manager = process.pid + 1;
    const roles = new Map([
      [manager, ""],
      [manager + 1, " --codex-plus-deepseek-mcp"],
      [manager + 2, " --codex-plus-image-mcp --agent fixture"],
      [manager + 3, " --codex-plus-hook"],
      [manager + 4, " --unknown"],
    ]);
    let snapshots = 0;
    process.kill = (pid, signal) => {
      console.log("signal", pid - manager, signal);
      if (scenario === "denied") throw Object.assign(new Error("denied"), { code: "EPERM" });
      roles.delete(pid);
    };
    cp.spawnSync = (program, args) => {
      if (program !== "/bin/ps" || !args.includes("-ww")) throw new Error("unexpected command");
      const field = args.at(-1);
      const result = { status: 0, stderr: "", stdout: "" };
      if (args.includes("-p")) {
        const pid = Number(args[args.indexOf("-p") + 1]);
        if (!roles.has(pid)) return { ...result, status: 1 };
        const value = field.includes("args") ? binary + roles.get(pid) : binary;
        return { ...result, stdout: pid + " " + value };
      }
      snapshots++;
      if (scenario === "overflow" || (scenario === "recheck-failure" && snapshots > 2)) {
        return { ...result, error: { code: "ENOBUFS" }, stdout: "sensitive arguments" };
      }
      if (scenario === "incomplete") return { ...result, stdout: "42 fixture" };
      if (scenario === "failure") return { ...result, status: 2, stderr: "sensitive arguments" };
      if (scenario === "duplicate") return { ...result, stdout: "42 first\\n42 second" };
      const rows = [process.pid + " fixture"];
      if (scenario === "manager" || scenario === "denied") {
        for (const pid of roles.keys()) rows.push(pid + " " + binary);
        rows.push((manager + 5) + " /usr/bin/file " + binary);
      } else if (scenario === "busy" || (scenario === "started" && snapshots > 2)) {
        rows.push(manager + " " + binary);
      }
      return { ...result, stdout: rows.join("\\n") + "\\n" };
    };
    cp.execFileSync = (program) => {
      if (program === "du") {
        if (scenario === "marked") fs.writeFileSync(dir + "/.keep", "");
        if (scenario === "changed") fs.utimesSync(dir, new Date(), new Date(Date.now() + 10000));
        return "12 directory";
      }
      if (program.endsWith("lsregister")) return console.log("unregister");
      throw new Error("unexpected command");
    };
    fs.renameSync = () => console.log("move");
    syncBuiltinESMExports();
    if (scenario === "manager" || scenario === "denied") {
      const { stopOldInstance } = await import("./scripts/local-build-processes.mjs");
      stopOldInstance(binary);
    } else {
      process.argv = ["node", "prune", "--apply", "--min-age-minutes", "0"];
      await import("./scripts/prune-local-builds.mjs");
    }
  `;
  return spawnSync(process.execPath, ["--input-type=module", "-e", source], {
    cwd: root, env: { SCENARIO: scenario, PATH: "" }, encoding: "utf8",
  });
}

test("仅停止固定管理器，拒绝信号时明确失败", (context) => {
  const result = simulate(context, "manager");
  assert.equal(result.status, 0, result.stderr);
  assert.equal(result.stdout.trim(), "signal 0 SIGTERM");
  assert.match(simulate(context, "denied").stderr, /EPERM/);
});

test("首轮与复查都须有完整的进程快照，异常时不泄漏进程参数", (context) => {
  for (const scenario of ["overflow", "incomplete", "recheck-failure", "failure", "duplicate"]) {
    const result = simulate(context, scenario);
    assert.equal(result.status, 1, scenario);
    assert.match(result.stderr, /ENOBUFS|快照不完整|ps 失败|无效的进程记录/);
    assert.doesNotMatch(result.stderr, /sensitive arguments/);
    assert.doesNotMatch(result.stdout, /unregister|move/);
  }
});

test("保留占用、刚启动、加了 .keep 或改动过的历史构建，只有空闲构建会注销和移动", (context) => {
  for (const scenario of ["busy", "started", "marked", "changed", "idle"]) {
    const result = simulate(context, scenario);
    assert.equal(result.status, 0, result.stderr);
    if (scenario === "idle") assert.match(result.stdout, /unregister\nmove/);
    else assert.doesNotMatch(result.stdout, /unregister|move/);
  }
});

test("重启入口遇到枚举、替换或启动错误立即停止，固定目录始终有完整程序", (context) => {
  const root = mkdtempSync(path.join(tmpdir(), "codex-relaunch-"));
  context.after(() => rmSync(root, { recursive: true, force: true }));
  const macos = path.join(root, "dist/local-build/Codex++.app/Contents/MacOS");
  const binary = path.join(macos, "CodexPlusPlus");
  for (const dir of ["scripts", "target/release", macos]) mkdirSync(path.resolve(root, dir), { recursive: true });
  for (const file of ["local-build-processes.mjs", "relaunch-local.mjs"]) {
    copyFileSync(new URL("../" + file, import.meta.url), path.join(root, "scripts", file));
  }
  writeFileSync(binary, "previous");
  writeFileSync(path.join(root, "target/release/codex-plus-plus"), "replacement");
  const source = `
    import cp from "node:child_process";
    import fs from "node:fs";
    import { syncBuiltinESMExports } from "node:module";
    const scenario = process.env.SCENARIO;
    cp.spawnSync = (command) => {
      if (command !== "/bin/ps") throw new Error("unexpected command");
      if (scenario === "snapshot") return { status: 2 };
      return { status: 0, stdout: process.pid + " fixture" };
    };
    cp.execFileSync = (command) => {
      if (command === "security") return "";
      if (command === "codesign") return;
      if (command === "open") throw new Error("open failed");
      throw new Error("unexpected command");
    };
    const rename = fs.renameSync;
    fs.renameSync = (before, after) => {
      if (scenario === "rename" && before.includes(".local-build-staging")) throw new Error("rename failed");
      rename(before, after);
    };
    syncBuiltinESMExports();
    process.argv = ["node", "relaunch", "--skip-build"];
    await import("./scripts/relaunch-local.mjs");
  `;
  for (const [scenario, error] of [["snapshot", /ps 失败/], ["rename", /rename failed/], ["open", /open failed/]]) {
    const result = spawnSync(process.execPath, ["--input-type=module", "-e", source], {
      cwd: root, env: { SCENARIO: scenario, PATH: "" }, encoding: "utf8",
    });
    assert.equal(result.status, 1, scenario);
    assert.match(result.stderr, error);
    assert.doesNotMatch(result.stdout, /prune-local-builds|完成：/);
    assert.equal(readFileSync(binary, "utf8"), scenario === "open" ? "replacement" : "previous");
  }
});
