// Codex++ 兼容宿主的 settings / loader / sessionPersistence 替身。
// settings：按命名空间（默认是插件自己那一行的 id）存一份 { value, revision }，初始值取该行的配置，
//   改动经 mutate / update 原子写到插件数据目录的 settings/ 下；管理器里改配置不会同步回来。
// loader：只告诉插件宿主里有哪些行。
// sessionPersistence：Codex 的会话日志不在 Codex++ 手里，findLog 一律说没有，插件就不会去删 Codex 的目录。

import { randomUUID } from 'node:crypto'
import { mkdirSync, readFileSync, readdirSync, renameSync, rmdirSync, unlinkSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import { SettingsConflictError } from './shims/dsh-settings.mjs'

const UNSAFE_KEYS = new Set(['__proto__', 'constructor', 'prototype'])
const SECRET_KEY = /key|token|secret|password/i
const clone = (value) => (value === undefined ? undefined : JSON.parse(JSON.stringify(value)))

// Windows 上别的进程正好打开着目标（读状态、列锁目录、杀毒扫描）时，改名和删除会短暂被拒。
// 这些操作都在同步临界区里，只能原地等一下再试。其他系统上同样的错误码是真的没权限，直接抛出。
const BUSY_CODES = ['EPERM', 'EACCES', 'EBUSY']
export function retryBusy(run, { platform = process.platform, timeout = 2000 } = {}) {
  const deadline = Date.now() + timeout
  for (;;) {
    try {
      return run()
    } catch (error) {
      if (platform !== 'win32' || !BUSY_CODES.includes(error.code) || Date.now() >= deadline) throw error
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 10)
    }
  }
}

// MCP、常驻桥接和定时器是不同进程。先准备带唯一持有者标记的非空目录，再原子改名抢锁。
// 只清理已退出进程的那一枚标记；并发回收者不能删掉后来者的非空目录。
function reclaimStateLock(lock) {
  try {
    const entries = readdirSync(lock)
    if (entries.length === 1) {
      const owner = entries[0]
      const match = /^([1-9]\d*)-[0-9a-f-]{36}$/.exec(owner)
      if (!match) return
      try {
        process.kill(Number(match[1]), 0)
        return
      } catch (error) {
        if (error.code !== 'ESRCH') return
      }
      rmdirSync(join(lock, owner))
    }
    if (entries.length <= 1) rmdirSync(lock)
  } catch (error) {
    // 占用类错误留给抢锁循环重试，超时后由它抛出。
    if (!['ENOENT', 'ENOTEMPTY', 'EEXIST', ...BUSY_CODES].includes(error.code)) throw error
  }
}

/** 临界区只做同步的读、改、写。交付任务、派发事件等都在释放锁后进行。 */
export async function withStateLock(file, update) {
  if (!file) return update()
  const lock = `${file}.lock`
  const owner = `${process.pid}-${randomUUID()}`
  const pending = `${lock}.${owner}`
  mkdirSync(join(pending, owner), { recursive: true })
  const deadline = Date.now() + 5000
  try {
    for (;;) {
      try {
        renameSync(pending, lock)
        break
      } catch (error) {
        if (!['EEXIST', 'ENOTEMPTY', ...BUSY_CODES].includes(error.code) || Date.now() >= deadline) throw error
        reclaimStateLock(lock)
        await delay(10)
      }
    }
    try {
      return update()
    } finally {
      retryBusy(() => renameSync(lock, pending))
    }
  } finally {
    retryBusy(() => rmdirSync(join(pending, owner)))
    retryBusy(() => rmdirSync(pending))
  }
}

export function writeState(file, value) {
  const temp = join(dirname(file), `.${randomUUID()}.tmp`)
  let written = false
  try {
    writeFileSync(temp, JSON.stringify(value), { flag: 'wx', mode: 0o600 })
    written = true
    retryBusy(() => renameSync(temp, file))
  } catch (error) {
    if (written || error.code !== 'EEXIST') {
      try { unlinkSync(temp) } catch {}
    }
    throw error
  }
}

function applyOp(target, op) {
  const path = Array.isArray(op?.path) ? op.path.map(String) : []
  if (path.length === 0 || path.some((key) => UNSAFE_KEYS.has(key))) throw new TypeError('settings 操作的 path 不合法')
  let node = target
  for (const key of path.slice(0, -1)) {
    if (node[key] === null || typeof node[key] !== 'object') node[key] = {}
    node = node[key]
  }
  const last = path[path.length - 1]
  if (op.op === 'set') node[last] = clone(op.value)
  else if (op.op === 'unset' || op.op === 'delete') delete node[last]
  else throw new TypeError(`不认识的 settings 操作 ${op.op}`)
}

function redact(value) {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) return clone(value)
  return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, SECRET_KEY.test(key) && typeof item === 'string' && item ? '********' : clone(item)]))
}

export function createSettings({ dataDir, rowId, config, emit = () => {} }) {
  const spaces = new Map()
  const fileOf = (ns) => (dataDir ? join(dataDir, 'settings', `${String(ns).replace(/[^\w.-]/g, '_')}.json`) : undefined)
  const load = (ns, writing = false) => {
    const name = String(ns)
    const file = fileOf(name)
    let space = spaces.get(name)
    if (file) {
      try {
        const saved = JSON.parse(readFileSync(file, 'utf8'))
        if (!Number.isSafeInteger(saved?.revision) || !Object.hasOwn(saved, 'value')) throw new Error('settings 文件格式无效')
        space = saved
      } catch (error) {
        if (error.code === 'ENOENT') space = undefined
        else if (writing) throw error
      }
    }
    if (!space && name === rowId) space = { value: clone(config ?? {}), revision: 1 }
    if (space) spaces.set(name, space)
    else spaces.delete(name)
    return space
  }
  const mutate = async (ns, ops, expectedRevision) => {
    const name = String(ns)
    const file = fileOf(name)
    const space = await withStateLock(file, () => {
      const current = load(name, true)
      if (!current) throw new Error(`settings namespace "${name}" 不存在`)
      if (expectedRevision !== undefined && expectedRevision !== current.revision) {
        throw new SettingsConflictError(`settings ${name} 的版本已经是 ${current.revision}，不是 ${expectedRevision}`, { ns: name, revision: current.revision })
      }
      const next = { value: clone(current.value) ?? {}, revision: current.revision + 1 }
      for (const op of Array.isArray(ops) ? ops : []) applyOp(next.value, op)
      if (file) writeState(file, next)
      spaces.set(name, next)
      return next
    })
    emit('settings/changed', [{ ns: name, revision: space.revision }])
    return { value: clone(space.value), revision: space.revision }
  }
  return {
    get: (ns) => clone(load(ns)?.value),
    describe({ redactSecrets = false } = {}) {
      for (const name of new Set([rowId, ...spaces.keys()])) load(name)
      return [...spaces].map(([ns, space]) => ({ ns, revision: space.revision, schema: { uid: ns }, value: redactSecrets ? redact(space.value) : clone(space.value) }))
    },
    // 设置页策略（auto: false 表示插件自带设置页）；宿主不生成表单，只记下来，返回撤销函数。
    configure: () => () => {},
    mutate,
    async update(ns, patch, expectedRevision) {
      const ops = Object.entries(patch ?? {}).map(([key, value]) => ({ op: value === undefined ? 'unset' : 'set', path: [key], value }))
      return mutate(ns, ops, expectedRevision)
    },
  }
}

export function createSessionPersistence() {
  return { async findLog() { return '' } }
}

/** entries：返回当前所有行的函数，每项形如 { options: { id, name, config }, fiber, disabled }。 */
export function createLoader({ entries, baseUrl = 'http://127.0.0.1' }) {
  return {
    entries: () => [...entries()],
    ctx: { baseUrl },
    await: () => Promise.resolve(),
  }
}
