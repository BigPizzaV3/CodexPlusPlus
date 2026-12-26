import { execFileSync, spawnSync } from "node:child_process";

// macOS 的 comm 是可执行文件路径，args 是完整命令行。两者分别放在末列，保留空格和长路径。
export function processSnapshot(field, pid) {
  const selection = pid === undefined ? ["-ax"] : ["-p", String(pid)];
  const result = spawnSync("/bin/ps", ["-ww", ...selection, "-o", `pid=,${field}=`], {
    encoding: "utf8",
    maxBuffer: 32 * 1024 * 1024,
  });
  // 枚举失败时不附带 ps 的原始输出，其他进程的参数可能含凭据。
  if (result.error || result.stderr || result.status !== 0) {
    if (pid !== undefined && result.status === 1 && !result.error && !result.stderr && !result.stdout) {
      return new Map(); // 查询期间该进程已退出
    }
    throw new Error(`无法确认本地构建的进程占用，ps 失败（${result.error?.code ?? result.signal ?? result.status}）`);
  }
  const entries = new Map();
  for (const line of result.stdout.trimEnd().split("\n")) {
    const match = line.match(/^\s*(\d+)\s+(\S.*)$/);
    if (!match || entries.has(Number(match[1]))) throw new Error("ps 返回了无效的进程记录，已停止操作");
    entries.set(Number(match[1]), match[2]);
  }
  if (!entries.has(pid ?? process.pid)) throw new Error("ps 进程快照不完整，已停止操作");
  return entries;
}

// 仅识别明确的 GUI 启动方式。MCP、钩子、更新助手及新增加的未知角色都保留。
export function isManagerCommand(binary, command) {
  if (command === binary) return true;
  if (!command?.startsWith(`${binary} `)) return false;
  return command.slice(binary.length).trim().split(/\s+/).every((arg) =>
    ["--autostart", "--show-update", "--background", "--helper-only"].includes(arg)
      || /^-psn_\d+_\d+$/.test(arg)
      || /^(codexplusplus|dreamskin):\/\//.test(arg));
}

export function stopOldInstance(binary) {
  const pids = [];
  for (const [pid, executable] of processSnapshot("comm")) {
    if (pid <= 1 || pid === process.pid || executable !== binary) continue;
    if (!isManagerCommand(binary, processSnapshot("args", pid).get(pid))) continue;
    if (processSnapshot("comm", pid).get(pid) !== binary) continue;
    try {
      process.kill(pid, "SIGTERM");
      pids.push(pid);
    } catch (error) {
      if (error.code !== "ESRCH") throw error;
    }
  }
  for (let attempt = 0; attempt < 25; attempt += 1) {
    if (!pids.some((pid) => processSnapshot("comm", pid).get(pid) === binary)) return;
    execFileSync("sleep", ["0.2"]);
  }
  throw new Error("固定开发实例未退出，已停止替换，请先结束该实例后重试。");
}
