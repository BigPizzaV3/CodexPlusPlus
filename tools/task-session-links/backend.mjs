// 只从当前 Codex++ 实例的环境定位任务和会话；页面只传编号，不能指定读写路径。
import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import { randomUUID } from "node:crypto";
import { DatabaseSync } from "node:sqlite";

const known = new Map([["task_started", "running"], ["task_complete", "finished"], ["turn_aborted", "aborted"]]);
const editable = new Set(["backlog", "todo", "in_progress", "in_review"]);

export function aggregate(status, states) {
  if (!editable.has(status) || !states.length) return status;
  if (states.includes("running")) return "in_progress";
  if (states.every(s => s === "finished")) return "in_review";
  // 中断、未开始或缺少记录时不能验收，也不能覆盖用户显式设置的终态。
  return status === "in_review" ? "in_progress" : status;
}

// 迁移后 sqlite/ 下可能仍留着一份能打开、却不再更新的库。
// 只比较当前实例内的会话时间。旧库中已经归档或删除的会话不能重新出现在列表中。
function openIndex(home) {
  const subdir = path.join(home, "sqlite");
  const files = fs.existsSync(subdir) ? fs.readdirSync(subdir)
    .filter(name => /\.(sqlite|db|sqlite3)$/.test(name))
    .sort().map(name => path.join(subdir, name)) : [];
  let best, newest = -1;
  for (const file of [path.join(home, "state_5.sqlite"), ...files]) {
    if (!fs.existsSync(file)) continue;
    let db;
    try {
      db = new DatabaseSync(file, { readOnly: true });
      db.prepare("SELECT id, rollout_path, first_user_message, archived FROM threads LIMIT 0").all();
      const columns = new Set(db.prepare("PRAGMA table_info(threads)").all().map(c => c.name));
      const clock = updateClock(columns);
      const at = db.prepare("SELECT MAX(" + clock + ") AS at FROM threads").get().at || 0;
      if (at > newest) {
        best?.close();
        best = db;
        newest = at;
      }
    } catch { /* 无会话表或暂不可读 */ }
    finally { if (db !== best) db?.close(); }
  }
  if (!best) throw new Error("当前实例的会话索引不可用");
  return best;
}

function updateClock(columns) {
  const times = ["updated_at_ms", "updated_at", "created_at_ms", "created_at"]
    .filter(key => columns.has(key)).map(key => key.endsWith("_ms") ? key : key + " * 1000");
  return times.length ? "COALESCE(" + times.join(", ") + ", 0)" : "0";
}

function sidebarNames(home) {
  const names = new Map();
  try {
    for (const line of fs.readFileSync(path.join(home, "session_index.jsonl"), "utf8").split("\n")) {
      try {
        const { id, thread_name } = JSON.parse(line);
        if (thread_name?.trim()) names.set(id, thread_name.trim());
      } catch { /* 跳过写入中的行 */ }
    }
  } catch { /* 没有独立名称索引时使用数据库名称 */ }
  return names;
}

const fold = value => (value || "").normalize("NFKC").toLowerCase();
function matchCost(field, term) {
  if (field === term) return 0;
  if (field.includes(term)) return 1;
  let from = 0;
  for (const char of term) {
    const at = field.indexOf(char, from);
    if (at < 0) return Infinity;
    from = at + char.length;
  }
  return 4;
}

// 同一套列兼容老索引和带侧栏名称的新索引。首条消息只在后台参与匹配。
function sessions(db, home, { id, query = "" }) {
  const columns = new Set(db.prepare("PRAGMA table_info(threads)").all().map(c => c.name));
  const extra = ["name", "title", "preview", "cwd", "source", "recency_at_ms", "recency_at"].filter(k => columns.has(k));
  const select = ["id", "first_user_message", ...extra, updateClock(columns) + " AS updated"].join(", ");
  const rows = db.prepare("SELECT " + select + " FROM threads WHERE " +
    (id ? "id = ?" : "COALESCE(archived,0) = 0")).iterate(...(id ? [id] : []));
  const names = sidebarNames(home);
  const terms = fold(query).trim().split(/\s+/).filter(Boolean);
  const result = [];
  for (const row of rows) {
    if (!id && /^\s*\{\s*"subagent"\s*:/.test(row.source)) continue;
    const name = row.name?.trim() || names.get(row.id);
    const title = name || row.title?.trim() || row.preview?.trim() || row.first_user_message?.trim() || row.id;
    let score = 0;
    if (terms.length) {
      const fields = [title, names.get(row.id), row.title, row.preview, row.first_user_message, row.cwd, row.id].map(fold);
      for (const term of terms) {
        const cost = Math.min(...fields.map((field, i) => matchCost(field, term) + (i > 1 ? 2 : 0)));
        if (!Number.isFinite(cost)) { score = Infinity; break; }
        score += cost;
      }
      if (!Number.isFinite(score)) continue;
    }
    const updatedAt = row.recency_at_ms || row.recency_at * 1000 || row.updated;
    result.push({ id: row.id, title: title.slice(0, 256), cwd: row.cwd, updatedAt, score });
  }
  return result.sort((a, b) => a.score - b.score || b.updatedAt - a.updatedAt || b.id.localeCompare(a.id));
}

// 从末尾向前读，不能因为一次长工具输出把 task_started 挤出尾部就认成已完成。
function latest(file) {
  const fd = fs.openSync(file, "r");
  try {
    let pos = fs.fstatSync(fd).size, suffix = "";
    const buf = Buffer.alloc(65536);
    while (pos > 0) {
      const len = Math.min(pos, buf.length);
      pos -= len;
      if (fs.readSync(fd, buf, 0, len, pos) !== len) return "unknown";
      const lines = (buf.toString("latin1", 0, len) + suffix).split("\n");
      // 只需 event_msg 行首，避免超长的工具结果反复拼接。
      suffix = pos ? lines.shift().slice(0, 65536) : "";
      for (let i = lines.length - 1; i >= 0; --i) {
        if (!/task_started|task_complete|turn_aborted/.test(lines[i]) || !lines[i].includes('"event_msg"')) continue;
        let obj;
        try { obj = JSON.parse(lines[i]); } catch {
          // 很长的 task_complete 可能含完整回复。只识别顶层事件及 payload 的首字段。
          const type = /^\{"timestamp":"[^"]+","type":"event_msg","payload":\{"type":"(task_started|task_complete|turn_aborted)"/.exec(lines[i])?.[1];
          if (type && lines[i].length >= 65536) return known.get(type);
          return "unknown";
        }
        if (obj.type === "event_msg" && known.has(obj.payload?.type)) return known.get(obj.payload.type);
      }
    }
    return "idle";
  } finally { fs.closeSync(fd); }
}

function taskHeader(file) {
  const st = fs.lstatSync(file, { throwIfNoEntry: false });
  if (!st?.isFile() || st.size > 4 * 1024 * 1024) return;
  const text = fs.readFileSync(file, "utf8");
  const match = /^\uFEFF?---\r?\n([\s\S]*?)^---\r?$/m.exec(text);
  if (!match || match.index !== 0) return;
  const header = match[1], status = /^status:[ \t]*"?([a-z_]+)"?[ \t]*\r?$/m.exec(header)?.[1];
  return { file, text, header, status, mode: st.mode & 0o777 };
}

function writeStatus(task, status) {
  if (status === task.status) return false;
  let updated = task.header;
  const now = Date.now();
  for (const [name, value] of Object.entries({ status, statusAt: now, updatedAt: now })) {
    const field = new RegExp("^" + name + ":[^\\r\\n]*", "m");
    const line = name + ": " + JSON.stringify(value);
    updated = field.test(updated) ? updated.replace(field, line) : updated + line + (updated.includes("\r\n") ? "\r\n" : "\n");
  }
  const tmp = task.file + "." + randomUUID() + ".tmp";
  fs.writeFileSync(tmp, task.text.replace(task.header, () => updated), { flag: "wx", mode: task.mode });
  try {
    // Codex++ 或用户在此期间修改/删除任务时放弃本次写入，下轮按新内容计算。
    if (!fs.lstatSync(task.file, { throwIfNoEntry: false })?.isFile() || fs.readFileSync(task.file, "utf8") !== task.text) return false;
    fs.renameSync(tmp, task.file);
    return true;
  } finally {
    if (fs.existsSync(tmp)) fs.unlinkSync(tmp);
  }
}

// 草稿没有会话 ID。只在出现新的同编号会话后，才把完成条件交回会话汇总。
function nativeGroups(db) {
  const groups = new Map();
  const auto = db.prepare("SELECT id, substr(first_user_message,1,4000) AS prompt FROM threads WHERE (archived IS NULL OR archived=0) AND instr(first_user_message,'[T-')>0");
  for (const row of auto.iterate()) {
    const id = /\[T-([1-9]\d*)\]/.exec(row.prompt)?.[1];
    if (!id) continue;
    if (!groups.has(id)) groups.set(id, new Set());
    groups.get(id).add(row.id);
  }
  return groups;
}

export function tracker({ tasks, home, sqlite }) {
  home = fs.realpathSync(home);
  let snapshot;
  const cache = new Map();
  function stateOf(file) {
    try {
      if (!file || !path.isAbsolute(file)) return "unknown";
      const real = fs.realpathSync(file);
      if (!["sessions", "archived_sessions"].some(d => real.startsWith(path.join(home, d) + path.sep))) return "unknown";
      const stat = fs.statSync(real);
      if (!stat.isFile()) return "unknown";
      const key = [stat.ino, stat.size, stat.mtimeMs].join(":");
      if (cache.get(real)?.key !== key) cache.set(real, { key, state: latest(real) });
      return cache.get(real).state;
    } catch { return "unknown"; }
  }

  return {
    scope: () => tasks,
    session({ id }) {
      if (typeof id !== "string" || !/^[\w-]+$/.test(id)) return null;
      const db = openIndex(sqlite);
      try { return sessions(db, home, { id })[0] || null; }
      finally { db.close(); }
    },
    // 同一轮翻页使用稳定快照，避免其他会话有新消息时跳行或重复。
    search({ query = "", page = 1, token }) {
      const size = 20;
      if (!snapshot || snapshot.token !== token || snapshot.query !== query) {
        const db = openIndex(sqlite);
        try { snapshot = { token: randomUUID(), query, items: sessions(db, home, { query }) }; }
        finally { db.close(); }
      }
      const total = snapshot.items.length;
      const pages = Math.max(1, Math.ceil(total / size));
      page = Math.max(1, Math.min(pages, Number.isSafeInteger(page) ? page : 1));
      return { page, pages, total, token: snapshot.token, items: snapshot.items.slice((page - 1) * size, page * size) };
    },
    project({ root }) {
      const db = openIndex(sqlite);
      try {
        const rows = db.prepare("SELECT project_id FROM project_roots WHERE path = ? ORDER BY position LIMIT 2").all(root);
        return rows.length === 1 ? rows[0].project_id : null;
      } finally { db.close(); }
    },
    prepare({ dir, id }) {
      if (dir !== tasks || !/^[1-9]\d*$/.test(id)) throw new Error("无效的任务编号或目录");
      const task = taskHeader(path.join(tasks, id + ".md"));
      if (!task) throw new Error("未找到任务");
      if (!["in_review", "in_progress"].includes(task.status)) return null;
      const db = openIndex(sqlite);
      try {
        return { token: randomUUID(), from: task.status, before: [...(nativeGroups(db).get(id) || [])] };
      } finally { db.close(); }
    },
    sync({ dir, links, pending = {} }) {
      if (dir !== tasks) throw new Error("任务目录与当前实例不一致");
      const states = Object.create(null), changed = [], released = [];
      if (!fs.lstatSync(tasks, { throwIfNoEntry: false })?.isDirectory()) return { states, changed, released };
      const db = openIndex(sqlite);
      try {
        const groups = nativeGroups(db);
        for (const id of [...Object.keys(links), ...Object.keys(pending)]) {
          if (/^[1-9]\d*$/.test(id) && !groups.has(id)) groups.set(id, new Set());
        }
        const find = db.prepare("SELECT rollout_path FROM threads WHERE id = ?");
        for (const [id, ids] of groups) {
          const draft = pending[id];
          if (!draft && !Object.hasOwn(links, id) && ids.size < 2) continue;
          const task = taskHeader(path.join(tasks, id + ".md"));
          const fresh = draft && [...ids].some(thread => !draft.before.includes(thread));
          const waiting = draft && !draft.cancel && !fresh && ["in_review","in_progress"].includes(task?.status);
          if (draft && !waiting) released.push({ id, token: draft.token });
          if (!task || (!editable.has(task.status) && !Object.hasOwn(links, id))) continue;
          for (const thread of links[id] || []) {
            if (typeof thread === "string" && /^[\w-]+$/.test(thread)) ids.add(thread);
          }
          const values = [...ids].map(thread => states[thread] ??= stateOf(find.get(thread)?.rollout_path));
          let status = aggregate(task.status, values);
          if (waiting) status = "in_progress";
          if (draft?.cancel && draft.from === "in_review" && !ids.size && task.status === "in_progress") status = "in_review";
          if (writeStatus(task, status)) changed.push(id);
        }
        return { states, changed, released };
      } finally { db.close(); }
    },
  };
}

export default function create() {
  const home = process.env.CODEX_HOME || path.join(os.homedir(), ".codex");
  const state = process.env.CODEX_PLUS_STATE_DIR || path.join(os.homedir(), ".codex-session-delete");
  return tracker({
    tasks: path.join(state, "tasks"),
    home,
    sqlite: process.env.CODEX_SQLITE_HOME || home,
  });
}
