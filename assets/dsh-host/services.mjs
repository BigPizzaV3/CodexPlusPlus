// dsh 插件的替身服务：让依赖 sessions / agents / sessionProjections / llm / fs / shell 等服务的插件也能在 Codex++ 里加载。
//
// dsh 的 agent 循环、会话存储不在 Codex++ 手里，这里的做法是：
//   - 会话镜像（SessionMirror）：钩子常驻进程把 Codex 钩子事件翻成 dsh 的会话日志事件（turn/start、user/message、
//     tool/call、tool/result、turn/end、compaction/*），追加到每个 Codex 会话的镜像里，再按 dsh 的语义派发
//     `session/event`、`tools/result`、`agent/status`、`agent/created`；插件自己 append 的领域事件（如 todo/write）
//     同样进镜像。镜像按会话写到插件数据目录，常驻进程重启后接着用。sessionProjections 在镜像上折叠。
//   - agents：每个镜像会话一个 agent 替身；steer / inject 在钩子事件里翻成钩子输出，钩子之外经 Codex++ 往
//     Codex 会话里插话（steer）或排到下一次提交（inject）。
//   - llm / sessionQuery / userQuestions / 读写 Codex 会话：经 host-call.mjs 调 Codex++。
//   - fs / subprocess / shell / web / credentials / storageDomain：本机 Node 实现，不做沙箱（与 dsh 本地实现一致）。
// 做不到的部分（新建 dsh 会话、PTY、沙箱策略、adapter 注册……）调用时抛错并说明原因。

import { spawn } from 'node:child_process'
import { randomUUID } from 'node:crypto'
import { existsSync, mkdirSync, readFileSync, readdirSync, renameSync, unlinkSync, writeFileSync } from 'node:fs'
import { lstat, readFile, readdir, stat, writeFile } from 'node:fs/promises'
import { dirname, isAbsolute, join, resolve as resolvePath, sep } from 'node:path'
import { pathToFileURL } from 'node:url'
import { hostCall, hostCallStream } from './host-call.mjs'
import { withStateLock, writeState } from './settings-services.mjs'
import { FsError } from './shims/dsh-fs.mjs'
import { DomainError } from './shims/dsh-storage-domain.mjs'
import { SessionQueryError, SubprocessExecutableNotFoundError, UserQuestionError, WebError } from './shims/dsh-errors.mjs'

/** 宿主能提供的服务（Cordis 自带的 logger / timer 一并算上）。 */
export const SUPPORTED_SERVICES = new Set([
  'tools', 'systemPrompt', 'logger', 'timer', 'skills',
  'sessions', 'sessionQuery', 'sessionProjections', 'agents', 'llm', 'commands',
  'fs', 'subprocess', 'shell', 'web', 'credentials', 'storageDomain', 'userQuestions', 'agentDefaultModel',
  'connection', 'schedule', 'webhookRuntime', 'jobs', 'workspaceRegistry', 'approval',
  'storage', 'spillStore', 'shellEnv', 'sessionTitle', 'tokenMeter', 'sessionTelemetry',
  'planMode', 'goals', 'subagents',
  'attachments', 'fileReferences', 'webServer', 'mcpResources', 'typert',
  'settings', 'loader', 'sessionPersistence',
])

/** 只在钩子常驻进程里才「活」的服务：MCP 进程里拿得到，但没有会话事件流入。 */
export const MIRROR_SERVICES = new Set(['sessions', 'sessionProjections', 'agents'])

const MAX_MIRROR_EVENTS = 2000
const DEFAULT_SESSION = 'codexpp-default-session'
const MAX_TEXT = 20_000

const freeze = (value) => {
  if (value && typeof value === 'object' && !Object.isFrozen(value)) {
    Object.freeze(value)
    for (const item of Object.values(value)) freeze(item)
  }
  return value
}

const textBlocks = (text) => [{ type: 'text', text: String(text ?? '') }]
const clip = (text) => (typeof text === 'string' && text.length > MAX_TEXT ? `${text.slice(0, MAX_TEXT)}…` : text)

function userMessage(text, source = { kind: 'user' }) {
  return freeze({ id: randomUUID(), role: 'user', content: textBlocks(text), source })
}

/** 消息 → 纯文本（bridge 把 steer / inject 的消息翻成钩子输出时用）。 */
export function messageText(message) {
  if (typeof message === 'string') return message
  const blocks = message?.content
  if (typeof blocks === 'string') return blocks
  if (!Array.isArray(blocks)) return ''
  return blocks.map((block) => (block?.type === 'text' && typeof block.text === 'string' ? block.text : '')).filter(Boolean).join('\n')
}

function assertJson(value, path = 'data') {
  const seen = new Set()
  const walk = (item, at) => {
    if (item === null || typeof item === 'string' || typeof item === 'boolean') return
    if (typeof item === 'number') {
      if (!Number.isFinite(item) || Object.is(item, -0)) throw new TypeError(`${at} 不是无损 JSON 数字`)
      return
    }
    if (typeof item !== 'object') throw new TypeError(`${at} 不是 JSON 值`)
    if (seen.has(item)) throw new TypeError(`${at} 有循环引用`)
    if (!Array.isArray(item) && Object.getPrototypeOf(item) !== Object.prototype && Object.getPrototypeOf(item) !== null) {
      throw new TypeError(`${at} 不是普通对象`)
    }
    seen.add(item)
    for (const [key, child] of Object.entries(item)) walk(child, `${at}.${key}`)
    seen.delete(item)
  }
  walk(value, path)
}

// ---------------------------------------------------------------------------
// 会话镜像
// ---------------------------------------------------------------------------

const MESSAGE_EVENTS = new Set(['system/message', 'developer/message', 'user/message', 'assistant/message', 'tool/result'])

class MirrorSession {
  constructor(mirror, id, header, events = []) {
    this.mirror = mirror
    this.id = id
    this.header = freeze({ version: 4, id, createdAt: Date.now(), isSeeded: false, ...header })
    this.events = events
    this.turn = events.reduce((turn, event) => (event.type === 'turn/start' ? Math.max(turn, Number(event.data?.turn) || 0) : turn), 0)
    this.model = undefined
  }

  get seq() {
    return this.events.length
  }

  append(type, data, options = {}) {
    if (typeof type !== 'string' || !type) throw new TypeError('会话事件类型不能为空')
    assertJson(data)
    const event = { type, seq: this.events.length, time: Date.now(), data: structuredClone(data) }
    if (MESSAGE_EVENTS.has(type)) {
      event.surfaceOp = options?.surfaceOp ?? 'append'
      if (Array.isArray(options?.sourceEventSeqs)) event.sourceEventSeqs = [...options.sourceEventSeqs]
    } else if (options?.surfaceOp !== undefined) {
      throw new TypeError(`${type} 不是消息事件，不能带 surfaceOp`)
    }
    freeze(event)
    this.events.push(event)
    if (this.events.length > MAX_MIRROR_EVENTS) this.events.splice(0, this.events.length - MAX_MIRROR_EVENTS)
    this.mirror.committed(this, event)
    return event
  }

  deriveMessages() {
    return freeze(this.events.flatMap((event) => {
      if (event.type === 'user/message') return [event.data]
      if (MESSAGE_EVENTS.has(event.type) && event.data?.message) return [event.data.message]
      return []
    }))
  }

  requestHeader() {
    return { config: { provider: providerOf(this.model), model: this.model ?? '' } }
  }

  requestContext() {
    return { provider: providerOf(this.model), model: this.model ?? '' }
  }

  eventAt(seq) {
    return this.events.find((event) => event.seq === seq)
  }

  snapshotEvents(from = 0, to = this.events.length) {
    return this.events.slice(from, to)
  }

  ownEvents() {
    return [...this.events]
  }
}

function providerOf(model) {
  const text = String(model ?? '')
  const slash = text.indexOf('/')
  return slash > 0 ? text.slice(0, slash) : 'codex'
}

export class SessionMirror {
  /**
   * @param {object} options
   * @param {string | undefined} options.dataDir 镜像落盘目录（不给则只在内存里）
   * @param {(event: string, args: unknown[]) => void} options.emit 派发 ctx 事件（emit 语义，监听器出错各自隔离）
   */
  constructor({ dataDir, emit }) {
    this.dataDir = dataDir
    this.emit = emit
    this.sessions = new Map()
    this.projections = new Map()
    this.projectionCache = new WeakMap()
    this.changeListeners = new Set()
    this.saveTimers = new Map()
  }

  path(id) {
    return this.dataDir ? join(this.dataDir, 'sessions', `${String(id).replace(/[^\w.-]/g, '_')}.json`) : undefined
  }

  /** 取会话镜像；没有就从落盘恢复或新建。 */
  ensure(id, header = {}) {
    // 没带会话 id 的钩子负载（旧版 Codex、测试）归到同一个默认会话。
    const key = String(id ?? '') || DEFAULT_SESSION
    let session = this.sessions.get(key)
    if (session) {
      if (header.cwd && !session.header.cwd) session.header = freeze({ ...session.header, cwd: header.cwd })
      return session
    }
    let stored
    const path = this.path(key)
    if (path && existsSync(path)) {
      try {
        stored = JSON.parse(readFileSync(path, 'utf8'))
      } catch {
        stored = undefined
      }
    }
    const events = Array.isArray(stored?.events) ? stored.events.map((event, seq) => freeze({ ...event, seq })) : []
    session = new MirrorSession(this, key, { ...(stored?.header ?? {}), ...(header.cwd ? { cwd: header.cwd } : {}) }, events)
    this.sessions.set(key, session)
    this.emit('session/created', [session])
    return session
  }

  committed(session, event) {
    this.scheduleSave(session)
    this.emit('session/event', [session, event])
    if (this.changeListeners.size) {
      for (const key of this.projections.keys()) {
        const before = this.projectionCache.get(session)?.get(key)?.state
        const after = this.stateOf(session, key)
        if (after !== before) {
          for (const listener of this.changeListeners) {
            try {
              listener(session, key, after, event.seq)
            } catch (error) {
              console.error(`[dsh-host] sessionProjections.onChanged 失败：${error?.message ?? error}`)
            }
          }
        }
      }
    }
  }

  scheduleSave(session) {
    const path = this.path(session.id)
    if (!path || this.saveTimers.has(session.id)) return
    this.saveTimers.set(session.id, setTimeout(() => {
      this.saveTimers.delete(session.id)
      this.save(session)
    }, 200))
  }

  save(session) {
    const path = this.path(session.id)
    if (!path) return
    try {
      mkdirSync(dirname(path), { recursive: true })
      const temp = `${path}.${process.pid}.tmp`
      writeFileSync(temp, JSON.stringify({ header: session.header, events: session.events }))
      renameSync(temp, path)
    } catch (error) {
      console.error(`[dsh-host] 会话镜像写入失败：${error?.message ?? error}`)
    }
  }

  flushAll() {
    for (const [id, timer] of this.saveTimers) {
      clearTimeout(timer)
      const session = this.sessions.get(id)
      if (session) this.save(session)
    }
    this.saveTimers.clear()
  }

  stateOf(session, key) {
    const definition = this.projections.get(key) ?? (key === 'tokenUsage' ? tokenUsage : undefined)
    if (!definition || !session) return undefined
    let cache = this.projectionCache.get(session)
    if (!cache) {
      cache = new Map()
      this.projectionCache.set(session, cache)
    }
    let entry = cache.get(key)
    if (!entry || entry.definition !== definition || entry.seq > session.events.length) {
      entry = { definition, seq: 0, state: definition.init(session.header, 0) }
      cache.set(key, entry)
    }
    // 镜像有上限，旧事件被裁掉时从头重算（序号仍按镜像里的位置）。
    for (let index = entry.seq; index < session.events.length; index++) {
      entry.state = definition.apply(entry.state, session.events[index])
    }
    entry.seq = session.events.length
    return entry.state
  }

  // ---- Codex 钩子 → dsh 会话日志 ----

  /** 一次钩子事件写进镜像，返回对应的镜像会话。 */
  recordHook(hookEvent, payload) {
    const session = this.ensure(payload?.session_id, { cwd: typeof payload?.cwd === 'string' ? payload.cwd : undefined })
    if (!session) return undefined
    if (payload?.model) session.model = payload.model
    const step = 1
    switch (hookEvent) {
      case 'UserPromptSubmit': {
        session.turn += 1
        session.append('turn/start', { turn: session.turn })
        session.append('user/message', userMessage(clip(String(payload?.prompt ?? ''))))
        break
      }
      case 'PreToolUse':
        session.append('tool/call', {
          turn: session.turn,
          step,
          callId: String(payload?.tool_use_id ?? ''),
          name: String(payload?.tool_name ?? ''),
          arguments: clip(JSON.stringify(payload?.tool_input ?? {})),
        })
        break
      case 'PostToolUse': {
        const output = typeof payload?.tool_response === 'string' ? payload.tool_response : JSON.stringify(payload?.tool_response ?? null)
        session.append('tool/result', {
          turn: session.turn,
          step,
          message: { id: randomUUID(), role: 'tool', toolCallId: String(payload?.tool_use_id ?? ''), content: textBlocks(clip(output)), source: { kind: 'tool', callId: String(payload?.tool_use_id ?? '') } },
        })
        break
      }
      case 'Stop': {
        // Codex 的 Stop 负载带这一轮最后一条助手回复：补进镜像，投影与 session/event 才看得到模型说了什么。
        const reply = typeof payload?.last_assistant_message === 'string' ? payload.last_assistant_message : ''
        if (reply.trim()) {
          session.append('assistant/message', {
            turn: session.turn,
            step,
            message: { id: randomUUID(), role: 'assistant', content: textBlocks(clip(reply)), source: { kind: 'model' } },
            stream: [],
          })
        }
        session.append('turn/end', { turn: session.turn, reason: { kind: 'completed' } })
        break
      }
      case 'PreCompact':
        session.append('compaction/start', { compactionId: randomUUID(), turn: session.turn || null })
        break
      case 'PostCompact':
        session.append('compaction/end', { compactionId: randomUUID(), turn: session.turn || null })
        break
      default:
        break
    }
    return session
  }
}

// ---------------------------------------------------------------------------
// agent 替身
// ---------------------------------------------------------------------------

export class AgentRegistry {
  constructor({ mirror, emit, serial }) {
    this.mirror = mirror
    this.emit = emit
    this.serial = serial
    this.agents = new Map()
    /** 当前钩子事件的 agent 与收集 steer / inject 的地方（bridge 用 AsyncLocalStorage 包住）。 */
    this.currentSink = () => undefined
  }

  get(id) {
    const key = String(id ?? '') || DEFAULT_SESSION
    let agent = this.agents.get(key)
    if (agent) return agent
    const session = this.mirror.ensure(key)
    if (!session) return undefined
    agent = this.create(session)
    this.agents.set(key, agent)
    return agent
  }

  create(session) {
    const registry = this
    let status = 'idle'
    let idleWaiters = []
    const pendingInject = []
    const sinkOf = () => {
      const sink = registry.currentSink()
      return sink?.agent === agent ? sink : undefined
    }
    const codexSteer = (message) => {
      void hostCall('sessions', 'steer', { id: session.id, input: messageText(message) }).catch((error) => {
        console.error(`[dsh-host] agent.steer 转给 Codex 失败：${error?.message ?? error}`)
      })
    }
    const inbox = {
      nextTurn: [],
      nextStep: [],
      clear() {
        const discarded = pendingInject.splice(0)
        inbox.nextTurn.length = 0
        inbox.nextStep.length = 0
        for (const message of discarded) registry.emit('agent/inbox/discarded', [{ agent, message }])
      },
      append(target, message) {
        ;(target === 'next-step' ? inbox.nextStep : inbox.nextTurn).push(message)
        pendingInject.push(message)
        registry.emit('agent/inbox/inserted', [{ agent, message }])
      },
      prepend(target, message) {
        ;(target === 'next-step' ? inbox.nextStep : inbox.nextTurn).unshift(message)
        pendingInject.unshift(message)
        registry.emit('agent/inbox/inserted', [{ agent, message }])
      },
      // 还没交给 Codex 的排队消息可以改：按消息对象或 id 找。已经进了 Codex 这一轮的改不了。
      replace(match, next) {
        const index = pendingIndex(match)
        if (index < 0) return false
        pendingInject[index] = next
        for (const list of [inbox.nextTurn, inbox.nextStep]) {
          const at = list.findIndex((item) => sameMessage(item, match))
          if (at >= 0) list[at] = next
        }
        return true
      },
      remove(match) {
        const index = pendingIndex(match)
        if (index < 0) return false
        const [message] = pendingInject.splice(index, 1)
        for (const list of [inbox.nextTurn, inbox.nextStep]) {
          const at = list.findIndex((item) => sameMessage(item, match))
          if (at >= 0) list.splice(at, 1)
        }
        registry.emit('agent/inbox/discarded', [{ agent, message }])
        return true
      },
      splice(start, deleteCount, ...items) {
        const removed = pendingInject.splice(start, deleteCount ?? pendingInject.length, ...items)
        inbox.nextTurn.splice(0, inbox.nextTurn.length, ...pendingInject)
        inbox.nextStep.length = 0
        for (const message of removed) registry.emit('agent/inbox/discarded', [{ agent, message }])
        for (const message of items) registry.emit('agent/inbox/inserted', [{ agent, message }])
        return removed
      },
    }
    const sameMessage = (item, match) => item === match || (match && typeof match === 'object' ? item?.id && item.id === match.id : item?.id === match)
    const pendingIndex = (match) => pendingInject.findIndex((item) => sameMessage(item, match))
    const agent = {
      id: session.id,
      session,
      inbox,
      ctx: undefined,
      get options() {
        return freeze({ provider: providerOf(session.model), model: session.model })
      },
      get status() {
        return status
      },
      /** 插到当前这一步：钩子里翻成「要求继续 / 补上下文」，钩子之外经 Codex 往这一轮插话。 */
      steer(message) {
        const sink = sinkOf()
        if (sink) sink.steer.push(message)
        else codexSteer(message)
      },
      /** 只排上下文：钩子里并进本次输出，钩子之外等下一次钩子（通常是下一条用户输入）带上。 */
      inject(message) {
        const sink = sinkOf()
        if (sink) sink.inject.push(message)
        else pendingInject.push(message)
      },
      send(message, target, wakeup) {
        if (wakeup && status === 'idle') agent.followup(message)
        else agent.inject(message)
      },
      /** 排一个新回合：经 Codex++ 在这个会话里发起一轮。 */
      followup(message) {
        void hostCall('sessions', 'startTurn', { id: session.id, input: messageText(message) }).catch((error) => {
          console.error(`[dsh-host] agent.followup 转给 Codex 失败：${error?.message ?? error}`)
        })
      },
      /** 中止正在跑的那一轮：经 Codex++ 中断 Codex 会话里进行中的回合。 */
      cancel() {
        void hostCall('sessions', 'interrupt', { id: session.id }).then(() => agent.setStatus('idle'), (error) => {
          console.error(`[dsh-host] agent.cancel 转给 Codex 失败：${error?.message ?? error}`)
        })
      },
      whenIdle() {
        return status === 'idle' ? Promise.resolve() : new Promise((resolve) => idleWaiters.push(resolve))
      },
      async runMaintenance(task) {
        return task(new AbortController().signal)
      },
      /** 取走钩子之外排下的上下文（bridge 在下一次钩子里并进输出）。 */
      takePending() {
        const taken = pendingInject.splice(0)
        inbox.nextTurn.length = 0
        inbox.nextStep.length = 0
        for (const message of taken) registry.emit('agent/inbox/claimed', [{ agent, message, turn: session.turn }])
        return taken
      },
      setStatus(next) {
        if (next === status) return
        status = next
        registry.emit('agent/status', [{ agent, status }])
        if (status === 'idle') {
          const waiters = idleWaiters
          idleWaiters = []
          for (const resolve of waiters) resolve()
        }
      },
    }
    return agent
  }

  list() {
    return [...this.agents.values()]
  }

  service() {
    const registry = this
    return {
      get: (id) => registry.get(id),
      list: () => registry.list(),
      roots: () => registry.list(),
      isOwnedBy: () => false,
      currentInitiator: () => registry.currentSink()?.agent,
      requireInitiator() {
        const agent = registry.currentSink()?.agent
        if (!agent) throw new Error('当前不在某个 agent 的事件里')
        return agent
      },
      withInitiator: (agent, fn) => fn(),
      withoutInitiator: (fn) => fn(),
      /**
       * 新建 agent：给了 sessionId 就挂到那个 Codex 会话上；没给就先经 Codex++ 新建一个 Codex 会话。
       * agent 仍是替身——跑模型的是 Codex 自己的循环，替身负责 steer / inject / followup / cancel 与事件。
       */
      async create(options = {}) {
        let id = options?.sessionId
        if (!id) {
          const cwd = options?.meta?.cwd
          const result = await hostCall('sessions', 'create', { options: cwd ? { cwd } : {} })
          id = result?.thread?.id
          if (!id) throw new Error('Codex 没有返回新会话的 id')
        }
        return registry.get(String(id))
      },
      async resume(options = {}) {
        if (!options?.sessionId) throw new Error('agents.resume 需要 sessionId')
        return registry.get(String(options.sessionId))
      },
    }
  }
}

// ---------------------------------------------------------------------------
// 经 Codex++ 的服务
// ---------------------------------------------------------------------------

const isCount = value => Number.isSafeInteger(value) && value >= 0

// Codex 的 input 包含缓存，output 包含推理。只拆一次，不把累计值当作本次请求。
function requestUsage(last) {
  const input = last?.input_tokens
  const output = last?.output_tokens
  const read = last?.cached_input_tokens ?? 0
  const write = last?.cache_write_input_tokens ?? 0
  if (![input, output, read, write].every(isCount) || read + write > input) return undefined
  const usage = { inputTokens: input - read - write, cacheReadTokens: read, cacheWriteTokens: write, outputTokens: output }
  if (isCount(last.reasoning_output_tokens)) usage.reasoningTokens = last.reasoning_output_tokens
  return usage
}

const tokenUsage = {
  init: () => undefined,
  apply(state, event) {
    const usage = event.type === 'assistant/message' && event.data?.usage
    if (!usage || !isCount(usage.inputTokens) || !isCount(usage.outputTokens)) return state
    return {
      uncachedInputTokens: (state?.uncachedInputTokens ?? 0) + usage.inputTokens,
      cacheReadTokens: (state?.cacheReadTokens ?? 0) + (isCount(usage.cacheReadTokens) ? usage.cacheReadTokens : 0),
      cacheWriteTokens: (state?.cacheWriteTokens ?? 0) + (isCount(usage.cacheWriteTokens) ? usage.cacheWriteTokens : 0),
      outputTokens: (state?.outputTokens ?? 0) + usage.outputTokens,
    }
  },
}

/** RPC 只取内置计数器，不跨插件暴露自定义投影的内部状态。 */
export function tokenUsageSnapshot(events) {
  const value = events.reduce(tokenUsage.apply, undefined)
  return { asOfSeq: events.at(-1)?.seq ?? -1, values: value ? { tokenUsage: value } : {} }
}

const settled = new Set(['completed', 'errored', 'interrupted', 'shutdown', 'not_found'])

/** Codex++ 会话事件 → dsh 会话日志事件。一次请求的块先挂在同一条回复上，最后再冻结。 */
export function mapCodexEvents(events, session = {}) {
  const out = []
  const calls = new Map()
  const activities = new Map()
  let turn = 0, step = 0, request, previousTotal, nativeTurn
  let model = session.model, effort = session.reasoningEffort
  const appendBlock = (event, time, block) => {
    if (!request) {
      if (model || effort) {
        const config = { ...(model ? { model } : {}), ...(effort ? { reasoningEffort: effort } : {}) }
        out.push({ time, type: 'request/header', data: { header: { config } } })
      }
      const message = { id: `codex-${event.seq}`, role: 'assistant', content: [], source: { kind: 'model' } }
      request = { turn, step: ++step, message, stream: [] }
      out.push({ time, type: 'assistant/message', data: request, surfaceOp: 'append' })
    }
    if (event.data?.id) request.message.id = String(event.data.id)
    request.message.content.push(block)
  }
  for (const event of Array.isArray(events) ? events : []) {
    const data = event?.data ?? {}
    const time = Number.isFinite(event?.time) ? event.time : Date.parse(event?.time) || 0
    const base = { time }
    switch (event?.type) {
      case 'turn/start':
        request = undefined
        step = 0
        nativeTurn = data.turn
        calls.clear()
        activities.clear()
        model = data.model || session.model
        effort = data.reasoningEffort || session.reasoningEffort
        turn += 1
        out.push({ ...base, type: 'turn/start', data: { turn } })
        break
      case 'user/message': {
        request = undefined
        const source = data.source?.kind === 'agent-message' ? data.source : { kind: 'user' }
        out.push({ ...base, type: 'user/message', data: { id: String(data.id || `codex-${event.seq}`), role: 'user', content: textBlocks(data.text), source }, surfaceOp: 'append' })
        break
      }
      case 'assistant/message':
        if (request?.message.content.some(block => block.type !== 'reasoning')) request = undefined
        appendBlock(event, time, { type: 'text', text: String(data.text ?? '') })
        break
      case 'assistant/reasoning':
        appendBlock(event, time, { type: 'reasoning', text: String(data.text ?? '') })
        break
      case 'tool/call': {
        const callId = String(data.callId ?? '')
        const call = { name: String(data.name ?? ''), arguments: typeof data.input === 'string' ? data.input : JSON.stringify(data.input ?? {}) }
        appendBlock(event, time, { type: 'tool-call', id: callId, ...call })
        if (callId) calls.set(callId, { turn, step })
        out.push({ ...base, type: 'tool/call', data: { turn, step, callId, ...call } })
        break
      }
      case 'tool/result': {
        const callId = String(data.callId ?? '')
        const at = calls.get(callId) ?? { turn, step: step || 1 }
        const message = { id: `codex-${event.seq}`, role: 'tool', toolCallId: callId, content: textBlocks(data.output), source: { kind: 'tool', callId } }
        out.push({ ...base, type: 'tool/result', data: { ...at, message }, surfaceOp: 'append' })
        break
      }
      case 'token/usage': {
        // 重复通知的累计值相同；不能用 last 去重，两次独立请求可能恰好同量。
        if (nativeTurn && data.turn && nativeTurn !== data.turn) break
        const total = data.total?.total_tokens ?? (isCount(data.total?.input_tokens) && isCount(data.total?.output_tokens)
          ? data.total.input_tokens + data.total.output_tokens : undefined)
        if (isCount(total) && total === previousTotal) break
        previousTotal = total
        const usage = requestUsage(data.last)
        if (request && usage) request.usage = usage
        if (isCount(data.contextWindow) && data.contextWindow > 0) out.push({ ...base, type: 'request/context', data: { contextWindow: data.contextWindow } })
        request = undefined
        break
      }
      case 'tool/item':
      case 'item/timing': {
        // 同一原生条目的结果和时间是一次活动，绝不把它推断成又一次工具调用。
        const id = data.itemId || data.callId
        if (!id) break
        if (!activities.has(id)) {
          const activity = { turn }
          activities.set(id, activity)
          out.push({ ...base, type: 'codex/activity', data: activity })
        }
        const activity = activities.get(id)
        for (const key of ['itemType', 'itemId', 'callId', 'server', 'tool', 'status']) {
          if (typeof data[key] === 'string') activity[key] = data[key]
        }
        if (Number.isSafeInteger(data.exitCode)) activity.exitCode = data.exitCode
        for (const key of ['durationMs', 'startedAtMs', 'completedAtMs']) if (isCount(data[key])) activity[key] = data[key]
        break
      }
      case 'agent/delegation': {
        const mode = ['continuable', 'one-shot', 'external'].includes(data.mode) ? data.mode : 'unknown'
        if (!data.to || !time || (mode === 'continuable' && !data.text)) break
        const catalog = { childId: data.to, childCreatedAt: time, mode }
        if (data.label) catalog.name = data.label
        if (data.text) catalog.label = data.text
        out.push({ ...base, type: 'subagent/catalog', data: catalog })
        break
      }
      case 'agent/status': {
        // 排队中的 agent/message 和未终结的状态均不是送达通知。
        if (!settled.has(data.status) || !data.from || !data.to) break
        const summary = `${data.label || data.from}: ${data.status}`
        const source = { kind: 'subagent-settled', form: 'notice', senderSessionId: data.from, recipientSessionId: data.to, status: data.status, summary }
        out.push({ ...base, type: 'user/message', surfaceOp: 'append', data: { id: `codex-agent-${event.seq}`, role: 'user', content: textBlocks(data.text || summary), source } })
        break
      }
      case 'turn/complete':
      case 'turn/aborted':
        request = undefined
        out.push({ ...base, type: 'turn/end', data: { turn, reason: { kind: event.type === 'turn/complete' ? 'completed' : 'aborted' } } })
        break
      case 'session/compacted':
        request = undefined
        out.push({ ...base, type: 'compaction/end', data: { compactionId: `codex-${event.seq}`, turn: turn || null } })
        break
      default:
        break
    }
  }
  return out.map((event, seq) => freeze({ ...event, seq }))
}

const epochMs = (value) => {
  const number = typeof value === 'number' ? value : Date.parse(value)
  if (!Number.isFinite(number)) return 0
  return number < 1e12 ? number * 1000 : number
}

function codexHeader(session) {
  const header = { version: 4, id: String(session?.id ?? ''), createdAt: epochMs(session?.createdAt), cwd: session?.cwd || undefined, isSeeded: false }
  for (const key of ['model', 'reasoningEffort', 'parentId', 'origin', 'agentNickname', 'agentRole']) {
    if (session?.[key]) header[key] = session[key]
  }
  return freeze(header)
}

// 钩子与 rollout 的本地轮号不一定从同一轮开始。历史是已落盘的前缀，按 callId
// 区分请求和结果，只在同轮去重正文；插件领域事件即使早于前缀末尾也要保留。
export function mergeSessionEvents(history, live = []) {
  if (!history.length || !live.length) return [...history, ...live]
  const tools = new Set()
  const messages = new Set()
  let end = 0, turn = 0, closed = false
  const toolKey = e => {
    const id = e.type === 'tool/call' ? e.data.callId : e.data.message?.toolCallId
    return id && `${e.type}:${id}`
  }
  const textKey = e => `${e.type}:${messageText(e.type === 'user/message' ? e.data : e.data.message)}`
  for (const event of history) {
    end = Math.max(end, event.time)
    switch (event.type) {
      case 'turn/start': turn = event.data.turn; closed = false; messages.clear(); break
      case 'turn/end': closed = true; break
      case 'user/message':
      case 'assistant/message': messages.add(textKey(event)); break
      case 'tool/call':
      case 'tool/result': tools.add(toolKey(event)); break
    }
  }
  const tail = []
  let nextTurn = turn
  for (const event of live) {
    switch (event.type) {
      case 'tool/call':
      case 'tool/result': {
        const key = toolKey(event)
        if (key && tools.has(key)) continue
        if (key) tools.add(key)
        break
      }
      case 'turn/start':
        if (event.time < end || (turn && !closed)) continue
        nextTurn++
        closed = false
        break
      case 'turn/end':
        if (event.time < end || closed) continue
        closed = true
        break
      case 'user/message':
      case 'assistant/message':
        if (nextTurn === turn && (event.time < end || messages.has(textKey(event)))) continue
        break
      case 'compaction/start':
      case 'compaction/end':
        if (event.time <= end) continue
        break
      default:
        tail.push(event)
        continue
    }
    tail.push(event.data.turn != null && nextTurn ? { ...event, data: { ...event.data, turn: nextTurn } } : event)
  }
  // 原生日志自身的顺序不能按时间重排（例如相同毫秒内并行完成的工具）。
  const merged = []
  let index = 0
  for (const event of history) {
    while (index < tail.length && tail[index].time < event.time) merged.push(tail[index++])
    merged.push(event)
  }
  return merged.concat(tail.slice(index)).map((event, seq) => freeze({ ...event, seq }))
}

export function createSessionQuery(mirror, { query = (method, params, signal) => hostCall('sessionQuery', method, params, { signal }) } = {}) {
  const record = (session) => ({ header: codexHeader(session), live: mirror?.sessions.has(String(session?.id)) ?? false, persisted: true, title: session?.title ?? '' })
  // 同一轮并发读取共用一次宿主调用；完成后立即释放，避免缓存全量日志或陈旧的计数。
  const pending = new Map()
  const readSession = async (value) => {
    const id = String(value)
    if (!pending.has(id)) {
      const read = async () => {
        const result = await query('readSession', { id })
        if (result?.session?.id !== id) throw new SessionQueryError(`session not found: ${id}`, 'SESSION_NOT_FOUND')
        return { session: codexHeader(result.session), inheritedEventCount: 0, events: mapCodexEvents(result.events, result.session) }
      }
      pending.set(id, read().finally(() => pending.delete(id)))
    }
    const read = await pending.get(id)
    return { ...read, events: [...read.events] }
  }
  return {
    async listSessions(signal) {
      return ((await query('listSessions', { limit: 200 }, signal)) ?? []).map(record)
    },
    async filterSessions(filters = [], signal) {
      const list = ((await query('listSessions', { limit: 500 }, signal)) ?? []).map(record)
      return list.filter((item) => (Array.isArray(filters) ? filters : []).every((filter) => {
        switch (filter?.kind) {
          case 'id':
            return filter.values?.includes(item.header.id)
          case 'cwd':
            return filter.values?.includes(item.header.cwd ?? null)
          case 'created-at':
            return (filter.from === undefined || item.header.createdAt >= filter.from) && (filter.to === undefined || item.header.createdAt <= filter.to)
          default:
            return true
        }
      }))
    },
    readSession,
    async readSurface(id) {
      const read = await readSession(id)
      return { ...read, lastSeq: read.events.length ? read.events.length - 1 : null }
    },
    async listEvents(id) {
      const read = await readSession(id)
      return read.events.map((event) => ({ sessionId: String(id), seq: event.seq, type: event.type, time: event.time, surface: event.surfaceOp !== undefined }))
    },
    async filterEvents(id, filters = []) {
      const types = new Set((Array.isArray(filters) ? filters : []).filter((filter) => filter?.kind === 'type').flatMap((filter) => filter.values ?? []))
      const read = await readSession(id)
      return read.events.filter((event) => !types.size || types.has(event.type))
    },
    async readTitle(id) {
      const title = await query('readTitle', { id: String(id) })
      return title ? { title: String(title), messageSeqs: [], source: { kind: 'provider', provider: 'codex' }, eventSeq: 0, updatedAt: Date.now() } : undefined
    },
    async readTitleSnapshots(ids) {
      return Promise.allSettled((ids ?? []).map((id) => this.readTitle(id)))
    },
    async readEvent({ sessionId, seq, before = 0, after = 0 } = {}) {
      const read = await readSession(sessionId)
      const index = read.events.findIndex((event) => event.seq === seq)
      if (index < 0) throw new SessionQueryError(`event not found: ${sessionId}#${seq}`, 'EVENT_NOT_FOUND')
      return { event: read.events[index], before: read.events.slice(Math.max(0, index - before), index), after: read.events.slice(index + 1, index + 1 + after) }
    },
    async traceSession(id) {
      return { sessionId: String(id), lineage: [String(id)] }
    },
    /**
     * dsh 的 observeSession 是某一时刻的切面：会话在本进程的镜像里（钩子常驻进程正跟着它）时给 live 切面，
     * 带上投影的当前值；否则从 Codex 的会话记录读一份 prepared 切面。之后的变化用 sessionProjections.onChanged / session/event 跟。
     */
    async observeSession(id, options = {}) {
      let read
      try { read = await readSession(id) } catch (error) {
        if (!mirror?.sessions.has(String(id))) throw error
      }
      const live = mirror?.sessions.get(String(id))
      const header = read?.session ?? live.header
      const events = freeze(mergeSessionEvents(read?.events ?? [], live?.events))
      const cursor = events.at(-1)?.seq ?? -1
      // 切面单独回放，不把历史写回有上限的钩子镜像，也不触发 session/created。
      const snapshot = { header, events }
      let projections
      if (options?.projectionMode !== 'none') {
        projections = tokenUsageSnapshot(events)
        const keys = [...(mirror?.projections.keys() ?? [])]
        const values = Object.fromEntries(keys.map(key => [key, mirror.stateOf(snapshot, key)]))
        projections.values = { ...projections.values, ...values }
      }
      const observation = {
        source: live ? 'live' : 'prepared',
        header,
        inheritedEventCount: 0,
        events,
        cursor,
        ...(projections ? { projections } : {}),
        retain: () => observation,
        [Symbol.dispose]() {},
      }
      return observation
    },
    async searchSessions({ query: text, limit, cursor } = {}) {
      const page = await query('searchSessions', { query: String(text ?? ''), limit, cursor })
      return { items: (page?.items ?? []).map(record), nextCursor: page?.nextCursor ?? null }
    },
    async searchEvents({ query: text, limit, cursor, sessionFilters } = {}) {
      const sessionId = sessionFilters?.find?.((filter) => filter?.kind === 'id')?.values?.[0]
      const page = await query('searchEvents', { query: String(text ?? ''), limit, cursor, ...(sessionId ? { sessionId } : {}) })
      return { items: (page?.items ?? []).map((item) => {
        const mapped = mapCodexEvents([item.event])
        return { sessionId: item.sessionId, event: mapped.find(event => event.type === item.event.type) ?? mapped[0] ?? null }
      }), nextCursor: page?.nextCursor ?? null }
    },
  }
}

/**
 * ctx.llm：stream 经 Codex++ 协议代理发请求，边收边把文字 / 推理增量翻成 dsh 的流式块（宿主调用通道的行式流）；
 * 工具调用与用量在回复结束后给出。插件经 registerAdapter 注册的模型供应商（provider 对得上时）直接用它的 stream。
 */
export function createLlm() {
  /** provider id → adapter（插件注册的模型供应商，只在本进程里给 ctx.llm 用；Codex 自己的请求不经过它）。 */
  const adapters = new Map()
  // dsh 消息 → Responses 输入条目：文字与图片进 message，助手的工具调用块成 function_call，tool 消息成 function_call_output。
  const promptOf = (options) => (options?.messages ?? []).flatMap((message) => {
    if (message?.role === 'tool') {
      return [{ type: 'function_call_output', call_id: String(message.toolCallId ?? ''), output: messageText(message) }]
    }
    const role = message?.role === 'assistant' ? 'assistant' : message?.role === 'system' || message?.role === 'developer' ? 'developer' : 'user'
    const blocks = Array.isArray(message?.content) ? message.content : [{ type: 'text', text: messageText(message) }]
    const parts = blocks.flatMap((block) => {
      if (block?.type === 'text' && block.text) return [{ type: role === 'assistant' ? 'output_text' : 'input_text', text: String(block.text) }]
      if (block?.type === 'image' && typeof block.data === 'string' && role !== 'assistant') {
        return [{ type: 'input_image', image_url: `data:${block.mimeType ?? 'image/png'};base64,${block.data}` }]
      }
      return []
    })
    const calls = blocks.filter((block) => block?.type === 'tool-call')
      .map((block) => ({ type: 'function_call', call_id: String(block.id), name: String(block.name), arguments: String(block.arguments ?? '{}') }))
    return [...(parts.length ? [{ role, content: parts }] : []), ...calls]
  })
  const adapterFor = (provider) => (provider ? adapters.get(String(provider)) : undefined)
  return {
    stream(options = {}) {
      const adapter = adapterFor(options.provider)
      if (adapter) return adapter.stream(options)
      return (async function* () {
        const model = options.provider && options.model && !String(options.model).includes('/') && options.provider !== 'codex'
          ? `${options.provider}/${options.model}`
          : options.model
        const tools = (options.tools ?? []).map((tool) => ({ name: String(tool.name), description: String(tool.description ?? ''), parameters: tool.parameters ?? { type: 'object', properties: {} } }))
        const iterator = hostCallStream('llm', 'stream', {
          input: promptOf(options),
          ...(options.system ? { instructions: String(options.system) } : {}),
          ...(model ? { model: String(model) } : {}),
          ...(options.reasoningEffort ? { reasoningEffort: String(options.reasoningEffort) } : {}),
          ...(options.maxTokens ? { maxOutputTokens: Number(options.maxTokens) } : {}),
          ...(options.temperature !== undefined ? { temperature: Number(options.temperature) } : {}),
          ...(tools.length ? { tools } : {}),
          ...(options.toolChoice ? { toolChoice: options.toolChoice } : {}),
        }, { signal: options.signal })
        // 增量按到达顺序开块：推理块、文字块各一个；换了种类就先把上一个块收尾。
        let index = 0
        const open = { reasoning: undefined, text: undefined }
        const streamed = { reasoning: '', text: '' }
        const closed = new Set()
        const finishBlock = function* (kind) {
          if (open[kind] === undefined || closed.has(kind)) return
          closed.add(kind)
          yield { type: 'block-end', index: open[kind], block: { type: kind, text: streamed[kind] } }
        }
        let result
        try {
          for (;;) {
            const step = await iterator.next()
            if (step.done) {
              result = step.value
              break
            }
            const delta = step.value
            const kind = delta?.type === 'reasoning' ? 'reasoning' : 'text'
            const text = String(delta?.text ?? '')
            if (!text || closed.has(kind)) continue
            if (open[kind] === undefined) {
              // 文字开始时把推理块收尾（dsh 的块顺序是推理在前）。
              if (kind === 'text') yield* finishBlock('reasoning')
              open[kind] = index++
              yield { type: 'block-start', index: open[kind], blockType: kind }
            }
            streamed[kind] += text
            yield { type: kind === 'text' ? 'text-delta' : 'reasoning-delta', index: open[kind], text }
          }
        } catch (error) {
          const aborted = options.signal?.aborted
          yield* finishBlock('reasoning')
          yield* finishBlock('text')
          yield { type: 'finish', reason: { kind: aborted ? 'aborted' : 'error', failure: { message: String(error?.message ?? error), code: aborted ? 'ABORTED' : 'LLM_ERROR' } } }
          return
        }
        // 没有流式增量的部分（上游不流式、或只在收尾事件里给）按整段回复补齐：推理、文字、各个工具调用。
        const reasoning = String(result?.reasoning ?? '')
        if (open.reasoning === undefined && reasoning && open.text === undefined) {
          open.reasoning = index++
          streamed.reasoning = reasoning
          yield { type: 'block-start', index: open.reasoning, blockType: 'reasoning' }
          yield { type: 'reasoning-delta', index: open.reasoning, text: reasoning }
        }
        yield* finishBlock('reasoning')
        const text = String(result?.text ?? '')
        const calls = Array.isArray(result?.toolCalls) ? result.toolCalls : []
        if (open.text === undefined && (text || !calls.length)) {
          open.text = index++
          streamed.text = text
          yield { type: 'block-start', index: open.text, blockType: 'text' }
          if (text) yield { type: 'text-delta', index: open.text, text }
        }
        yield* finishBlock('text')
        for (const call of calls) {
          const block = { type: 'tool-call', id: String(call.callId ?? randomUUID()), name: String(call.name ?? ''), arguments: typeof call.arguments === 'string' ? call.arguments : JSON.stringify(call.arguments ?? {}) }
          yield { type: 'block-start', index, blockType: 'tool-call' }
          yield { type: 'tool-call-delta', index, id: block.id, name: block.name, argumentsDelta: block.arguments }
          yield { type: 'block-end', index, block }
          index += 1
        }
        const usage = result?.usage ?? {}
        yield {
          type: 'usage',
          usage: {
            inputTokens: Number(usage.input_tokens ?? usage.prompt_tokens ?? 0),
            outputTokens: Number(usage.output_tokens ?? usage.completion_tokens ?? 0),
            totalTokens: Number(usage.total_tokens ?? 0) || undefined,
          },
        }
        yield { type: 'finish', reason: { kind: calls.length ? 'tool-calls' : 'stop' } }
      })()
    },
    listProviders() {
      return [{ id: 'codex', name: 'Codex（经 Codex++）' }, ...[...adapters.values()].map((adapter) => ({ id: adapter.id, name: adapter.name }))]
    },
    async listModels(provider) {
      const adapter = adapterFor(provider)
      if (adapter) return adapter.listModels()
      const listed = await hostCall('llm', 'listModels', {})
      return (listed?.models ?? []).map((model) => ({ provider: 'codex', id: String(model?.id ?? model), name: String(model?.name ?? model?.id ?? model) }))
    },
    async resolveModelInfo(provider, model) {
      const adapter = adapterFor(provider)
      if (adapter) return adapter.resolveModel(model)
      return { provider, model, contextWindow: undefined }
    },
    resolveCallConfig(config) {
      return config
    },
    /**
     * 插件注册模型供应商：ctx.llm.stream({ provider }) 对得上时直接用它的 stream（同一个宿主进程里）。
     * Codex 自己的模型请求不经过它——要给 Codex 加供应商，请在 Codex++ 拓展清单里声明 providers。
     */
    // dsh 的写法：registerAdapter(providers, adapter)，adapter 是 LlmAdapter 子类（providerInfo / listModels /
    // resolveModel / stream(options)）；返回的撤销函数带 replace(next) 换一组 provider。也认早期的 { id, stream } 单对象写法。
    registerAdapter(providers, adapter) {
      if (!Array.isArray(providers)) {
        adapter = providers
        providers = [String(adapter?.id ?? adapter?.provider ?? '')]
      }
      if (typeof adapter?.stream !== 'function') throw new TypeError('registerAdapter(providers, adapter)：adapter 需要 stream(options)')
      const owned = new Set()
      const commit = (list) => {
        if (!list.length) throw new Error('an adapter must register at least one provider')
        for (const provider of list) {
          if (!provider) throw new Error('adapter provider names must be non-empty')
          if (provider === 'codex') throw new Error('provider codex 由 Codex++ 提供，不能顶替')
          if (adapters.has(provider) && !owned.has(provider)) throw new Error(`an adapter for provider "${provider}" is already registered`)
        }
        // providerInfo 来自插件，可能抛错。整组准备好后再替换，避免留下拿不到撤销句柄的半组注册。
        const next = new Map()
        for (const provider of list) {
          const info = typeof adapter.providerInfo === 'function' ? adapter.providerInfo(provider) : undefined
          next.set(provider, {
            id: provider,
            name: String(info?.name ?? adapter.name ?? provider),
            stream: (options) => adapter.stream(options),
            listModels: async () => (typeof adapter.listModels === 'function' ? adapter.listModels(provider) : []),
            resolveModel: async (model) => (typeof adapter.resolveModel === 'function'
              ? adapter.resolveModel(provider, model)
              : typeof adapter.resolveModelInfo === 'function' ? adapter.resolveModelInfo(model) : { provider, id: model, name: model }),
          })
        }
        for (const provider of owned) adapters.delete(provider)
        owned.clear()
        for (const [provider, entry] of next) {
          adapters.set(provider, entry)
          owned.add(provider)
        }
      }
      commit(providers.map(String))
      let released = false
      const dispose = () => {
        released = true
        for (const provider of owned) adapters.delete(provider)
        owned.clear()
      }
      dispose.replace = (next) => {
        if (released) throw new Error('a disposed adapter registration cannot replace its routes')
        commit((next ?? []).map(String))
      }
      return dispose
    },
    registerConfigurableProviders() {
      return () => {}
    },
  }
}

/**
 * 问用户。dsh 的 user-questions/request 是 waterfall：插件可以先答（不调 next）或改写，链尾才真的在 Codex 页面里弹框。
 * @param waterfall (event, args, fallback) => Promise：宿主的 waterfall 派发。
 */
export function createUserQuestions(waterfall = (_event, _args, fallback) => fallback()) {
  const service = {
    ask(request = {}) {
      return waterfall('user-questions/request', [request], () => service.askInCodex(request))
    },
    async askInCodex(request = {}) {
      const questions = Array.isArray(request.questions) ? request.questions : []
      if (!questions.length) throw new UserQuestionError('没有问题', 'EMPTY_QUESTIONS')
      const answers = []
      for (const question of questions) {
        const options = (question.options ?? []).map((option) => ({ value: String(option.label), label: String(option.label), description: option.description }))
        let reply
        try {
          reply = await hostCall('ui', 'ask', {
            title: String(question.header || question.question || ''),
            message: [question.header ? question.question : '', question.detail].filter(Boolean).join('\n\n'),
            ...(options.length ? { options } : { input: { placeholder: '' } }),
          }, { signal: request.signal })
        } catch (error) {
          throw new UserQuestionError(`无法在 Codex 里提问：${error?.message ?? error}`, 'NO_PROVIDER')
        }
        if (!reply) throw new UserQuestionError('用户取消了提问', 'ASK_ABORTED')
        answers.push(options.length ? { id: question.id, selected: [String(reply.value ?? reply.text ?? '')] } : { id: question.id, selected: [], custom: String(reply.text ?? reply.value ?? '') })
      }
      return { answers }
    },
    async askTimed(request, callId, timeoutMs) {
      return service.ask({ ...request, signal: AbortSignal.timeout(Math.max(1000, Number(timeoutMs) || 60_000)) })
    },
    answer() {
      return false
    },
  }
  return service
}

/**
 * 审批（dsh-user-approval）：request 先过 approval/request waterfall（插件可直接放行 / 拒绝），链尾按策略决定——
 * 策略 never 直接放行，ask 在 Codex 页面里弹框问用户。Codex 自己的审批另走 PermissionRequest 钩子（见 bridge）。
 */
export function createApproval(waterfall = (_event, _args, fallback) => fallback()) {
  const policies = new WeakMap()
  const askUser = async (req) => {
    let reply
    try {
      reply = await hostCall('ui', 'ask', {
        title: `允许调用 ${req.toolName}？`,
        message: String(req.displayReason?.zh ?? req.displayReason?.en ?? req.reason ?? ''),
        options: [{ value: 'rejected', label: '拒绝' }, { value: 'allowed-once', label: '允许一次' }],
      }, { signal: req.signal })
    } catch {
      return 'unavailable'
    }
    return reply ? (reply.value === 'allowed-once' ? 'allowed-once' : 'rejected') : 'cancelled'
  }
  return {
    config: { policy: 'ask' },
    setPolicy(agent, policy) {
      if (agent && typeof agent === 'object') policies.set(agent, policy === 'never' ? 'never' : 'ask')
    },
    overrideOf: () => undefined,
    request(req = {}) {
      return waterfall('approval/request', [req], async () => (policies.get(req.agent) === 'never' ? 'allowed-once' : askUser(req)))
    },
  }
}

// ---------------------------------------------------------------------------
// 本机实现
// ---------------------------------------------------------------------------

const FS_CODES = { ENOENT: 'FS_NOT_FOUND', ENOTDIR: 'FS_NOT_DIRECTORY', EACCES: 'FS_PERMISSION_DENIED', EPERM: 'FS_PERMISSION_DENIED', EISDIR: 'FS_NOT_REGULAR_FILE' }
const fsError = (error, path) => (error instanceof FsError ? error : new FsError(`${path}: ${error?.message ?? error}`, FS_CODES[error?.code] ?? 'FS_IO_ERROR', { cause: error }))
const versionOf = (info) => `${info.mtimeMs}:${info.size}`

/**
 * 本机 fs（dsh 的 FileSystem）。写 / 改之前问插件的 fs/write-intent、fs/edit-intent（第一个给出意图的监听器说了算），
 * 读到 / 确认不存在时发 fs/observed（同 dsh 的「先读后写」由插件自己实现）。
 */
export function createFs(events = {}) {
  const waterfall = events.waterfall ?? ((_event, _args, fallback) => fallback())
  const emit = events.emit ?? (() => {})
  const observe = (value, info) => emit('fs/observed', [target(pathOf(value)), info ? { kind: 'present', version: info.version } : { kind: 'absent' }, undefined])
  const target = (path) => freeze({ targetKey: path, displayPath: path })
  const pathOf = (value) => (typeof value === 'string' ? value : value?.targetKey)
  const fs = {
    sandboxMode: undefined,
    async resolve(path, { cwd } = {}) {
      return target(isAbsolute(path) ? resolvePath(path) : resolvePath(cwd || process.cwd(), path))
    },
    processPath: (value) => pathOf(value),
    fileUrl: (value) => pathToFileURL(pathOf(value)).href,
    contains: (parent, child) => {
      const base = pathOf(parent).replace(/[\\/]+$/, '')
      const inner = pathOf(child)
      return inner === base || inner.startsWith(`${base}/`) || inner.startsWith(`${base}\\`)
    },
    async stat(value) {
      try {
        const info = await stat(pathOf(value))
        const result = { version: versionOf(info), type: info.isFile() ? 'file' : info.isDirectory() ? 'directory' : 'other', size: info.size }
        observe(value, result)
        return result
      } catch (error) {
        if (error?.code === 'ENOENT') {
          observe(value, undefined)
          return undefined
        }
        throw fsError(error, pathOf(value))
      }
    },
    async lstat(path, { cwd } = {}) {
      const full = isAbsolute(path) ? path : resolvePath(cwd || process.cwd(), path)
      try {
        const info = await lstat(full)
        return { version: versionOf(info), type: info.isSymbolicLink() ? 'symlink' : info.isFile() ? 'file' : info.isDirectory() ? 'directory' : 'other', size: info.size }
      } catch (error) {
        if (error?.code === 'ENOENT') return undefined
        throw fsError(error, full)
      }
    },
    async readText(value) {
      try {
        return await readFile(pathOf(value), 'utf8')
      } catch (error) {
        throw fsError(error, pathOf(value))
      }
    },
    async streamText(value) {
      const text = await fs.readText(value)
      return (async function* () {
        yield text
      })()
    },
    async readBytes(value, signal, maxBytes) {
      const bytes = await readFile(pathOf(value)).catch((error) => {
        throw fsError(error, pathOf(value))
      })
      if (Number.isFinite(maxBytes) && bytes.length > maxBytes) throw new FsError(`${pathOf(value)} 超过 ${maxBytes} 字节`, 'FS_TOO_LARGE')
      return new Uint8Array(bytes)
    },
    async readByteRange(value, { offset = 0, length } = {}) {
      const bytes = await fs.readBytes(value)
      return bytes.slice(offset, length === undefined ? undefined : offset + length)
    },
    async listDir(value) {
      try {
        const entries = await readdir(pathOf(value), { withFileTypes: true })
        return entries.map((entry) => ({ name: entry.name, type: entry.isFile() ? 'file' : entry.isDirectory() ? 'directory' : 'other', target: target(join(pathOf(value), entry.name)) }))
      } catch (error) {
        throw fsError(error, pathOf(value))
      }
    },
    async writeText(value, content, given) {
      const path = pathOf(value)
      const expected = given ?? await waterfall('fs/write-intent', [target(path), undefined], async () => undefined)
      const before = await readFile(path, 'utf8').catch(() => null)
      if (expected?.kind === 'createIfAbsent' && before !== null) throw new FsError(`${path} 已存在`, 'FS_STALE_VERSION')
      if (expected?.kind === 'replaceIfVersion') {
        const current = await fs.stat(value)
        if (current?.version !== expected.version) throw new FsError(`${path} 已被改过`, 'FS_STALE_VERSION')
      }
      try {
        mkdirSync(dirname(path), { recursive: true })
        await writeFile(path, String(content))
      } catch (error) {
        throw fsError(error, path)
      }
      const info = await fs.stat(value)
      return { operation: before === null ? 'create' : 'update', version: info?.version, before, after: String(content) }
    },
    async editText(value, { oldString, newString, replaceAll } = {}, given) {
      const path = pathOf(value)
      const expected = given ?? await waterfall('fs/edit-intent', [target(path), undefined], async () => undefined)
      const before = await fs.readText(value)
      if (expected?.version) {
        const current = await fs.stat(value)
        if (current?.version !== expected.version) throw new FsError(`${path} 已被改过`, 'FS_STALE_VERSION')
      }
      const count = before.split(String(oldString)).length - 1
      if (count === 0) throw new FsError(`${path} 里找不到要替换的文字`, 'FS_EDIT_NOT_FOUND')
      if (count > 1 && !replaceAll) throw new FsError(`${path} 里要替换的文字出现了 ${count} 次`, 'FS_AMBIGUOUS_EDIT')
      const after = replaceAll ? before.split(String(oldString)).join(String(newString)) : before.replace(String(oldString), () => String(newString))
      await writeFile(path, after)
      const info = await fs.stat(value)
      return { version: info?.version, before, after }
    },
    async watch() {
      return async () => {}
    },
  }
  return fs
}

function collector(mode) {
  if (!mode || typeof mode !== 'object') return undefined
  const limit = Math.max(0, Number(mode.maxBytes) || 1024 * 1024)
  let text = ''
  let lossy = false
  return {
    push(chunk) {
      if (text.length >= limit) {
        lossy = true
        return
      }
      text += chunk
      if (text.length > limit) {
        text = text.slice(0, limit)
        lossy = true
      }
    },
    readFrom(offset = 0) {
      return { text: text.slice(offset), nextOffset: text.length, lossy }
    },
  }
}

export function createSubprocess() {
  return {
    spawn({ argv, cwd, stdio = {}, env, signal } = {}) {
      if (!Array.isArray(argv) || !argv.length) throw new TypeError('spawn 需要 argv')
      const pipeOf = (mode) => (mode === 'inherit' ? 'ignore' : mode === 'ignore' ? 'ignore' : 'pipe')
      const stdinMode = stdio.stdin && typeof stdio.stdin === 'object' ? 'pipe' : pipeOf(stdio.stdin ?? 'ignore')
      const child = spawn(argv[0], argv.slice(1), { cwd, env: env ? { ...process.env, ...env } : process.env, stdio: [stdinMode, pipeOf(stdio.stdout), pipeOf(stdio.stderr)], windowsHide: true, signal })
      if (stdio.stdin && typeof stdio.stdin === 'object') child.stdin.end(String(stdio.stdin.data ?? ''))
      const out = collector(stdio.stdout)
      const err = collector(stdio.stderr)
      if (out) child.stdout?.setEncoding('utf8').on('data', (chunk) => out.push(chunk))
      if (err) child.stderr?.setEncoding('utf8').on('data', (chunk) => err.push(chunk))
      const done = new Promise((resolve) => {
        child.on('error', () => resolve({ exitCode: null, signal: 'SPAWN_FAILED' }))
        child.on('close', (exitCode, exitSignal) => resolve({ exitCode, signal: exitSignal }))
      })
      return {
        stdin: stdio.stdin === 'pipe' ? child.stdin : undefined,
        stdout: out ? undefined : child.stdout ?? undefined,
        stderr: err ? undefined : child.stderr ?? undefined,
        collected: { stdout: out, stderr: err },
        done,
        terminate: () => child.kill(),
        async waitForExit(waitSignal) {
          await Promise.race([done, new Promise((resolve) => waitSignal?.addEventListener?.('abort', resolve, { once: true }))])
          return child.exitCode !== null || child.signalCode !== null
        },
      }
    },
    async resolveExecutable(command) {
      const which = process.platform === 'win32' ? 'where' : 'which'
      const found = await new Promise((resolve) => {
        const child = spawn(which, [command], { stdio: ['ignore', 'pipe', 'ignore'], windowsHide: true })
        let output = ''
        child.stdout.setEncoding('utf8').on('data', (chunk) => {
          output += chunk
        })
        child.on('error', () => resolve(''))
        child.on('close', () => resolve(output.trim().split(/\r?\n/)[0] ?? ''))
      })
      if (!found) throw new SubprocessExecutableNotFoundError(command)
      return found
    },
    async terminalEnvironment() {
      return { platform: process.platform === 'win32' ? 'windows' : 'posix', defaultShell: process.env.SHELL }
    },
    async spawnTerminal() {
      throw new Error('Codex++ 里没有终端（PTY）服务')
    },
  }
}

export function createShell() {
  const isWindows = process.platform === 'win32'
  return {
    sandboxMode: undefined,
    resolve(options = {}) {
      return { ...options, timeoutMs: Math.min(Number(options.timeoutMs) || 120_000, 600_000), stdoutMaxBytes: Number(options.stdoutMaxBytes) || 1024 * 1024 }
    },
    async execute(spec) {
      const argv = isWindows ? ['powershell.exe', '-NoProfile', '-Command', spec.command] : [process.env.SHELL || '/bin/bash', '-lc', spec.command]
      const started = Date.now()
      let timedOut = false
      let status = 'running'
      let stdout = ''
      let stderr = ''
      const child = spawn(argv[0], argv.slice(1), { cwd: spec.workdir || process.cwd(), env: { ...process.env, ...(spec.env ?? {}) }, stdio: ['pipe', 'pipe', 'pipe'], detached: !isWindows, windowsHide: true })
      const terminateChild = (sig = 'SIGTERM') => {
        if (!isWindows && typeof child.pid === 'number' && child.pid > 0) {
          try {
            process.kill(-child.pid, sig)
            return true
          } catch {
            // 进程组已退出时回退到直接终止子进程
          }
        }
        try {
          return child.kill(sig)
        } catch {
          return false
        }
      }
      if (spec.stdin !== undefined) child.stdin.end(String(spec.stdin))
      else child.stdin.end()
      child.stdout.setEncoding('utf8').on('data', (chunk) => {
        if (stdout.length < spec.stdoutMaxBytes) stdout += chunk
      })
      child.stderr.setEncoding('utf8').on('data', (chunk) => {
        if (stderr.length < spec.stdoutMaxBytes) stderr += chunk
      })
      const timer = spec.onExpiry === 'none' ? undefined : setTimeout(() => {
        timedOut = true
        terminateChild()
      }, spec.timeoutMs)
      const abort = () => terminateChild()
      if (spec.signal?.aborted) {
        terminateChild()
      } else {
        spec.signal?.addEventListener?.('abort', abort, { once: true })
      }
      const cleanup = () => {
        clearTimeout(timer)
        spec.signal?.removeEventListener?.('abort', abort)
      }
      const execution = {
        get status() {
          return status
        },
        exitCode: null,
        signal: null,
        done: undefined,
        observed: { stdout: '', stderr: '' },
        readOutput: () => ({ delta: stdout, lossy: stdout.length >= spec.stdoutMaxBytes }),
        kill: (sig) => terminateChild(sig),
        async result() {
          await execution.done
          return {
            exitCode: execution.exitCode,
            signal: execution.signal,
            timedOut,
            aborted: Boolean(spec.signal?.aborted),
            timeoutMs: spec.timeoutMs,
            durationMs: Date.now() - started,
            stdout: { text: stdout, truncated: stdout.length >= spec.stdoutMaxBytes },
            stderr: { text: stderr, truncated: stderr.length >= spec.stdoutMaxBytes },
          }
        },
      }
      execution.done = new Promise((resolve) => {
        child.on('error', (error) => {
          cleanup()
          stderr += String(error?.message ?? error)
          status = 'completed'
          resolve()
        })
        child.on('close', (code, signal) => {
          cleanup()
          execution.exitCode = code
          execution.signal = signal
          status = signal ? 'killed' : 'completed'
          resolve()
        })
      })
      return execution
    },
  }
}

export function createWeb() {
  return {
    async fetch({ url } = {}, signal) {
      const response = await fetch(String(url), { signal, redirect: 'follow' }).catch((error) => {
        throw new WebError(`抓取 ${url} 失败：${error?.message ?? error}`, 'WEB_FETCH_FAILED')
      })
      const type = response.headers.get('content-type') ?? ''
      const limit = 512 * 1024
      let content = ''
      let truncated = false
      if (response.body && typeof response.body.getReader === 'function') {
        const reader = response.body.getReader()
        const decoder = new TextDecoder('utf-8', { fatal: false })
        let received = 0
        try {
          while (true) {
            const { done, value } = await reader.read()
            if (done) break
            if (!value || value.byteLength === 0) continue
            const remaining = limit - received
            if (value.byteLength > remaining) {
              if (remaining > 0) {
                content += decoder.decode(value.subarray(0, remaining), { stream: true })
                received += remaining
              }
              truncated = true
              await reader.cancel().catch(() => {})
              break
            }
            content += decoder.decode(value, { stream: true })
            received += value.byteLength
          }
        } finally {
          reader.releaseLock?.()
        }
        content += decoder.decode()
      } else {
        const full = await response.text()
        truncated = full.length > limit
        content = truncated ? full.slice(0, limit) : full
      }
      return { url: response.url, statusCode: response.status, body: { kind: type.includes('html') ? 'html' : 'text', content }, truncated }
    },
    async search() {
      throw new WebError('Codex++ 里没有联网搜索服务', 'WEB_PROVIDER_UNAVAILABLE')
    },
    registerFetchProvider() {
      return () => {}
    },
    registerSearchProvider() {
      return () => {}
    },
  }
}

/** ctx.credentials：引用的是环境变量，取值先看插件配置里同名的键，再看进程环境。 */
/**
 * 凭据（dsh 的 credentials）：先看插件自己存的（set 写在插件数据目录的 credentials.json，权限 600），
 * 再看插件配置里同名的键，最后看环境变量。写入后发 credentials/reference-updated 与 credentials/record-updated。
 */
export function createCredentials(config, { dataDir, emit = () => {} } = {}) {
  const path = dataDir ? join(dataDir, 'credentials.json') : undefined
  const readStore = () => {
    if (!path || !existsSync(path)) return {}
    try {
      return JSON.parse(readFileSync(path, 'utf8'))
    } catch {
      return {}
    }
  }
  const writeStore = (store) => {
    if (!path) throw new Error('凭据需要插件数据目录（只在 Codex++ 起的插件进程里可写）')
    mkdirSync(dirname(path), { recursive: true })
    writeFileSync(path, JSON.stringify(store), { mode: 0o600 })
  }
  const nameOf = (ref) => (typeof ref === 'string' ? ref : ref?.name ?? ref?.key)
  const lookup = (ref) => {
    const name = nameOf(ref)
    if (!name) return undefined
    const stored = readStore()[name]
    if (typeof stored === 'string' && stored) return { value: stored, source: 'stored' }
    const fromConfig = config && typeof config === 'object' ? config[name] : undefined
    if (typeof fromConfig === 'string' && fromConfig) return { value: fromConfig, source: 'config' }
    if (typeof process.env[name] === 'string' && process.env[name]) return { value: process.env[name], source: 'env' }
    return undefined
  }
  const changed = (ref, name) => {
    emit('credentials/reference-updated', [typeof ref === 'object' && ref ? ref : { name }])
    emit('credentials/record-updated', [name])
  }
  return {
    async resolve(ref) {
      return lookup(ref)
    },
    async describe(ref) {
      const found = lookup(ref)
      return { configured: Boolean(found), source: found?.source, writable: Boolean(path) }
    },
    async set(ref, value) {
      const name = nameOf(ref)
      if (!name) throw new Error('凭据需要 name')
      writeStore({ ...readStore(), [name]: String(value ?? '') })
      changed(ref, name)
    },
    async unset(ref) {
      const name = nameOf(ref)
      const store = readStore()
      if (!name || !(name in store)) return
      delete store[name]
      writeStore(store)
      changed(ref, name)
    },
    async readRecord(key) {
      const value = readStore()[nameOf(key)]
      return typeof value === 'string' ? { key: nameOf(key), configured: true } : undefined
    },
    async listRecords() {
      return Object.keys(readStore()).map((key) => ({ key, configured: true }))
    },
  }
}

/** ctx.storageDomain：每个领域一个 JSON 文件。MCP 和桥接宿主共用同一份数据。 */
export function createStorageDomain(dataDir, emit = () => {}) {
  const open = new Map()
  return {
    async open(spec) {
      const name = String(spec?.name ?? '')
      if (!name) throw new DomainError('领域缺少 name', 'missing-key')
      if (open.has(name)) throw new DomainError(`领域 ${name} 已经打开`, 'already-open')
      const path = dataDir ? join(dataDir, 'storage', `${name.replace(/[^\w.-]/g, '_')}.json`) : undefined
      const initial = { version: spec.version ?? 1, global: spec.global?.initial, tables: {} }
      let current = initial
      const load = () => {
        if (!path) return current
        try {
          const stored = JSON.parse(readFileSync(path, 'utf8'))
          if (!stored?.tables || typeof stored.tables !== 'object' || Array.isArray(stored.tables)) {
            throw new DomainError(`领域 ${name} 文件格式无效`, 'invalid-data')
          }
          return { ...initial, ...stored }
        } catch (error) {
          if (error.code === 'ENOENT') return initial
          throw error
        }
      }
      current = load()
      const read = () => {
        // 读取异常时仍可访问最后一次成功的快照。写入必须另读候选值，防止 update 原地修改缓存。
        try { current = load() } catch {}
        return current
      }
      let closed = false
      const live = () => {
        if (closed) throw new DomainError(`领域 ${name} 已关闭`, 'closed')
      }
      const edit = (change) => withStateLock(path, () => {
        live()
        const next = { ...load(), version: initial.version }
        if (change(next) === false) return false
        if (path) writeState(path, next)
        current = next
        return true
      })
      const keyOf = (key) => (typeof key === 'string' ? key : JSON.stringify(key))
      open.set(name, true)
      return {
        global: {
          get: () => read().global,
          async set(value) {
            await edit((next) => { next.global = value })
          },
        },
        table(tableName) {
          live()
          if (!Object.hasOwn(spec.tables ?? {}, tableName)) throw new DomainError(`领域 ${name} 没有表 ${tableName}`, 'missing-key')
          const rows = (state) => Object.hasOwn(state.tables, tableName) ? state.tables[tableName] : {}
          const changeTable = (change) => edit((next) => {
            const table = new Map(Object.entries(rows(next)))
            if (change(table) === false) return false
            next.tables = { ...next.tables, [tableName]: Object.fromEntries(table) }
          })
          const put = async (key, update) => {
            const id = keyOf(key)
            let value
            await changeTable((table) => {
              value = update(table.get(id))
              table.set(id, value)
            })
            emit('domain/changed', [{ domain: name, table: tableName, key: id, operation: 'put', value }])
            return value
          }
          return {
            get(key) {
              const table = rows(read())
              const id = keyOf(key)
              return Object.hasOwn(table, id) ? table[id] : undefined
            },
            entries: () => Object.entries(rows(read())),
            keys: () => Object.keys(rows(read())),
            get size() {
              return Object.keys(rows(read())).length
            },
            async put(key, value) {
              await put(key, () => value)
            },
            async delete(key) {
              const id = keyOf(key)
              const removed = await changeTable((table) => table.delete(id))
              if (removed) emit('domain/changed', [{ domain: name, table: tableName, key: id, operation: 'delete' }])
              return removed
            },
            update: put,
          }
        },
        async close() {
          closed = true
          open.delete(name)
        },
      }
    },
  }
}

// ---------------------------------------------------------------------------
// schedule：定时往会话里发一条消息
// ---------------------------------------------------------------------------

export class ScheduleInputError extends Error {
  constructor(message) {
    super(message)
    this.name = 'ScheduleInputError'
    this.code = 'SCHEDULE_INPUT'
  }
}

const WEEKDAYS = ['sun', 'mon', 'tue', 'wed', 'thu', 'fri', 'sat']

/** 某个时区里的「现在」：年月日、时分、星期（0=周日）。 */
function zonedParts(date, timeZone) {
  try {
    const parts = Object.fromEntries(new Intl.DateTimeFormat('en-US', {
      timeZone: timeZone || undefined, hourCycle: 'h23', year: 'numeric', month: 'numeric', day: 'numeric', hour: 'numeric', minute: 'numeric', weekday: 'short',
    }).formatToParts(date).map((part) => [part.type, part.value]))
    return { year: Number(parts.year), month: Number(parts.month), day: Number(parts.day), hour: Number(parts.hour) % 24, minute: Number(parts.minute), weekday: WEEKDAYS.indexOf(String(parts.weekday).slice(0, 3).toLowerCase()) }
  } catch {
    throw new ScheduleInputError(`不认识的时区：${timeZone}`)
  }
}

function parseClock(text) {
  const match = /^(\d{1,2}):(\d{2})$/.exec(String(text ?? ''))
  if (!match || Number(match[1]) > 23 || Number(match[2]) > 59) throw new ScheduleInputError(`时间要写成 HH:MM：${text}`)
  return { hour: Number(match[1]), minute: Number(match[2]) }
}

/** 五段 cron（分 时 日 月 星期），先完整校验并展开，再做匹配，避免短路跳过非法字段。 */
function parseCron(expression) {
  const fields = String(expression).trim().split(/\s+/)
  if (fields.length !== 5) throw new ScheduleInputError('cron 要五段：分 时 日 月 星期')
  const limits = [[0, 59], [0, 23], [1, 31], [1, 12], [0, 7]]
  return fields.map((field, index) => {
    const [min, max] = limits[index]
    const values = new Set()
    for (const part of field.split(',')) {
      const match = /^(\*|\d+)(?:-(\d+))?(?:\/(\d+))?$/.exec(part)
      if (!match || (match[1] === '*' && match[2])) throw new ScheduleInputError(`cron 字段不对：${part}`)
      const from = match[1] === '*' ? min : Number(match[1])
      const to = match[2] ? Number(match[2]) : (match[1] === '*' || match[3] ? max : from)
      const step = Number(match[3] ?? 1)
      if (from < min || to > max || from > to || step < 1 || step > max - min + 1) {
        throw new ScheduleInputError(`cron 字段超出范围：${part}`)
      }
      // 星期范围允许 7 表示星期日；范围和步长计算完成后才归一化。
      for (let value = from; value <= to; value += step) values.add(index === 4 && value === 7 ? 0 : value)
    }
    return values
  })
}

/** 记录这一分钟是否该触发。lastFiredAt 防止同一分钟内触发两次。 */
export function scheduleDue(record, now = new Date()) {
  const minuteStart = Math.floor(now.getTime() / 60000) * 60000
  if (record.lastFiredAt && record.lastFiredAt >= minuteStart && record.kind !== 'every') return false
  switch (record.kind) {
    case 'after':
    case 'at':
      return !record.lastFiredAt && now.getTime() >= record.dueAt
    case 'every':
      return now.getTime() >= (record.lastFiredAt || record.scheduledAt) + record.everySeconds * 1000
    case 'daily': {
      const parts = zonedParts(now, record.timeZone)
      return parts.hour === record.hour && parts.minute === record.minute
    }
    case 'weekly': {
      const parts = zonedParts(now, record.timeZone)
      return parts.hour === record.hour && parts.minute === record.minute && record.weekdays.includes(WEEKDAYS[parts.weekday])
    }
    case 'cron': {
      const parts = zonedParts(now, record.timeZone)
      const fields = parseCron(record.expression)
      return [parts.minute, parts.hour, parts.day, parts.month, parts.weekday].every((value, index) => fields[index].has(value))
    }
    default:
      return false
  }
}

function normalizeSchedule(input, now = Date.now()) {
  const prompt = String(input?.prompt ?? '').trim()
  if (!prompt) throw new ScheduleInputError('定时任务要有 prompt')
  const base = { id: randomUUID(), title: String(input?.title || prompt.slice(0, 40)), prompt, scheduledAt: now }
  if (input?.after_seconds !== undefined) {
    const seconds = Number(input.after_seconds)
    if (!(seconds > 0)) throw new ScheduleInputError('after_seconds 要大于 0')
    return { ...base, kind: 'after', dueAt: now + seconds * 1000 }
  }
  if (input?.at !== undefined) {
    const at = typeof input.at === 'string' ? Date.parse(input.at) : Date.parse(`${input.at.date}T${input.at.time}`)
    if (!Number.isFinite(at)) throw new ScheduleInputError(`at 不是合法时间：${JSON.stringify(input.at)}`)
    return { ...base, kind: 'at', dueAt: at }
  }
  if (input?.every_seconds !== undefined) {
    const seconds = Number(input.every_seconds)
    if (!(seconds >= 60)) throw new ScheduleInputError('every_seconds 至少 60（Codex++ 每分钟检查一次）')
    return { ...base, kind: 'every', everySeconds: seconds }
  }
  if (input?.daily) {
    zonedParts(new Date(), input.daily.time_zone)
    return { ...base, kind: 'daily', ...parseClock(input.daily.time), timeZone: input.daily.time_zone }
  }
  if (input?.weekly) {
    zonedParts(new Date(), input.weekly.time_zone)
    const weekdays = (input.weekly.weekdays ?? []).map((day) => String(day).slice(0, 3).toLowerCase())
    if (!weekdays.length || weekdays.some((day) => !WEEKDAYS.includes(day))) throw new ScheduleInputError('weekly.weekdays 要写 mon … sun')
    return { ...base, kind: 'weekly', ...parseClock(input.weekly.time), timeZone: input.weekly.time_zone, weekdays }
  }
  if (input?.cron) {
    parseCron(input.cron.expression)
    zonedParts(new Date(), input.cron.time_zone)
    return { ...base, kind: 'cron', expression: String(input.cron.expression), timeZone: input.cron.time_zone }
  }
  throw new ScheduleInputError('要给 after_seconds、at、every_seconds、daily、weekly、cron 之一')
}

/** ctx.schedule：记录存在插件数据目录的 schedules.json（MCP 进程与钩子常驻进程共用），由配套拓展包的定时任务每分钟检查。 */
export function createSchedule(dataDir, emit) {
  const path = dataDir ? join(dataDir, 'schedules.json') : undefined
  const memory = { sessions: {}, history: [] }
  const read = () => {
    if (!path) return memory
    try {
      return JSON.parse(readFileSync(path, 'utf8'))
    } catch (error) {
      if (error.code !== 'ENOENT') throw error
      return { sessions: {}, history: [] }
    }
  }
  const edit = (update) => withStateLock(path, () => {
    const state = read()
    const result = update(state)
    // 任务在抢锁前已被删除、改期或领取时，返回 undefined 跳过写入。
    if (result !== undefined && path) writeState(path, state)
    return result
  })
  const recordsOf = (state, sessionId) => {
    const key = String(sessionId ?? '')
    return Object.hasOwn(state.sessions, key) ? state.sessions[key] : []
  }
  const due = (record, now) => {
    try {
      return record && !record.done && scheduleDue(record, now)
    } catch {
      return false
    }
  }
  const changed = () => emit?.('schedule/changed', [])
  const view = (record) => {
    const { lastFiredAt, dueAt, everySeconds, hour, minute, timeZone, weekdays, expression, ...rest } = record
    const time = hour !== undefined ? `${String(hour).padStart(2, '0')}:${String(minute).padStart(2, '0')}` : undefined
    return {
      ...rest,
      ...(dueAt !== undefined ? { dueAt: new Date(dueAt).toISOString() } : {}),
      ...(everySeconds !== undefined ? { every_seconds: everySeconds } : {}),
      ...(time ? { time, time_zone: timeZone } : {}),
      ...(weekdays ? { weekdays } : {}),
      ...(expression ? { expression, time_zone: timeZone } : {}),
      ...(lastFiredAt ? { lastFiredAt: new Date(lastFiredAt).toISOString() } : {}),
    }
  }
  const service = {
    async create(sessionId, input) {
      const record = normalizeSchedule(input)
      const id = String(sessionId ?? '')
      if (!id) throw new ScheduleInputError('定时任务要指定会话')
      await edit((state) => {
        state.sessions = { ...state.sessions, [id]: [...recordsOf(state, id), record] }
        return record
      })
      changed()
      return view(record)
    },
    async list({ sessionId } = {}) {
      return recordsOf(read(), sessionId).map(view)
    },
    async catalog() {
      return Object.entries(read().sessions).flatMap(([sessionId, records]) => records.map((record) => ({ ...view(record), sessionId, status: record.done ? 'done' : 'active' })))
    },
    async history({ sessionId } = {}) {
      return read().history.filter((item) => !sessionId || item.sessionId === sessionId)
    },
    async delete({ sessionId, id } = {}) {
      const removed = await edit((state) => {
        const list = recordsOf(state, sessionId)
        const rest = list.filter((record) => record.id !== id)
        if (rest.length === list.length) return
        state.sessions[String(sessionId)] = rest
        return true
      })
      if (!removed) return false
      changed()
      return true
    },
    async update({ sessionId, id, ...input } = {}) {
      const next = await edit((state) => {
        const list = recordsOf(state, sessionId)
        const index = list.findIndex((record) => record.id === id)
        if (index < 0) throw new ScheduleInputError(`没有定时任务 ${id}`)
        list[index] = { ...normalizeSchedule({ prompt: list[index].prompt, title: list[index].title, ...input }), id }
        return list[index]
      })
      changed()
      return view(next)
    },
    /** 每分钟由配套拓展包的后台调用：到点的往会话里发起一轮。返回本次触发的记录。 */
    async tick(now = new Date(), deliver = (sessionId, prompt) => hostCall('sessions', 'startTurn', { id: sessionId, input: prompt })) {
      const fired = []
      for (const [sessionId, records] of Object.entries(read().sessions)) {
        for (const candidate of records) {
          if (!due(candidate, now)) continue
          // 逐条在锁内重查并领取，先持久化本次触发时间。等上一条交付期间，后面的任务仍能被取消或改期。
          const record = await edit((state) => {
            const current = recordsOf(state, sessionId).find((item) => item.id === candidate.id)
            if (!due(current, now)) return
            current.lastFiredAt = now.getTime()
            if (current.kind === 'after' || current.kind === 'at') current.done = true
            return current
          })
          if (!record) continue
          const entry = { sessionId, id: record.id, title: record.title, firedAt: now.toISOString() }
          try {
            await deliver(sessionId, `[定时任务：${record.title}]\n${record.prompt}`)
          } catch (error) {
            entry.error = String(error?.message ?? error)
          }
          // 交付期间任务可能已改写或删除，只把结果追加到最新历史。
          await edit((state) => {
            state.history = [...state.history, entry].slice(-200)
            return entry
          })
          fired.push(entry)
        }
      }
      if (fired.length) changed()
      return fired
    },
  }
  return service
}

// ---------------------------------------------------------------------------
// webhookRuntime：外部请求（Codex++ 后台的 /ext/<拓展>/webhook/<kind>）触发新会话
// ---------------------------------------------------------------------------

export function createWebhookRuntime() {
  const rules = new Map()
  return {
    rules,
    register(rule) {
      if (!rule || typeof rule.id !== 'string' || typeof rule.kind !== 'string' || typeof rule.run !== 'function') {
        throw new TypeError('webhookRuntime.register 需要 { id, kind, run }')
      }
      if (rules.has(rule.id)) throw new Error(`webhook 规则 ${rule.id} 已注册`)
      rules.set(rule.id, rule)
      return async () => {
        if (rules.get(rule.id) === rule) rules.delete(rule.id)
      }
    },
    /** 交给匹配的规则；规则返回 { prompt, workspacePath, title, model } 就新建一个 Codex 会话跑 prompt。 */
    async dispatch(delivery, { signal } = {}) {
      const started = []
      for (const rule of rules.values()) {
        if (rule.kind !== delivery.kind) continue
        let plan
        try {
          plan = await rule.run(delivery, signal ?? new AbortController().signal)
        } catch (error) {
          started.push({ rule: rule.id, error: String(error?.message ?? error) })
          continue
        }
        if (!plan?.prompt) {
          started.push({ rule: rule.id, skipped: true })
          continue
        }
        try {
          const result = await hostCall('sessions', 'create', {
            input: String(plan.prompt),
            options: { ...(plan.workspacePath ? { cwd: String(plan.workspacePath) } : {}), ...(plan.model?.model ? { model: String(plan.model.model) } : {}) },
          })
          const threadId = result?.thread?.id
          if (threadId && plan.title) await hostCall('sessions', 'rename', { id: threadId, name: String(plan.title) }).catch(() => {})
          started.push({ rule: rule.id, sessionId: threadId ?? null })
        } catch (error) {
          started.push({ rule: rule.id, error: String(error?.message ?? error) })
        }
      }
      return started
    },
  }
}

// ---------------------------------------------------------------------------
// jobs：后台任务登记处（跨进程）
// ---------------------------------------------------------------------------

/** 跨进程共享的任务快照里最多带多少输出（尾部）。 */
const JOB_SNAPSHOT_OUTPUT = 64 * 1024
const JOB_POLL_MS = 300
/** 还没结束的状态：「正在停止」也不算结束。 */
const jobActive = (status) => status === 'running' || status === 'stopping'

/** 新任务的游标和容量都以 UTF-8 字节计。截断时跳过开头不完整的字符。 */
function outputTail(bytes, limit) {
  let start = Math.max(0, bytes.length - limit)
  while (start < bytes.length && (bytes[start] & 0xc0) === 0x80) start++
  return bytes.subarray(start)
}

/** 进程是否还在（任务快照里记着跑它的进程）。 */
function processAlive(pid) {
  try {
    process.kill(Number(pid), 0)
    return true
  } catch (error) {
    return error?.code === 'EPERM'
  }
}

/**
 * dsh 的 jobs：任务在启动它的进程里跑；`dir`（所有插件、所有 Codex++ 起的 Node 进程共用）里写每个任务的快照，
 * 别的进程（MCP 进程、各包的常驻进程）的 list / get / read / wait 读快照，kill 写一个停止请求文件，由跑任务的进程接手。
 * 不给 dir 时只在当前进程里登记。
 */
export function createJobs(emit, { dir } = {}) {
  const jobs = new Map()
  const listeners = new Set()
  const view = (job, output = job.output) => ({
    id: job.id, kind: job.kind, label: job.label, owner: job.owner, status: job.status, progress: job.progress,
    detail: job.detail, startedAt: job.startedAt, finishedAt: job.finishedAt,
    output: { total: job.outputTotal, earliest: job.outputTotal - output.length },
  })
  const snapshotPath = (id) => (dir ? join(dir, `${String(id).replace(/[^\w.-]/g, '_')}.json`) : undefined)
  const killPath = (id) => (dir ? join(dir, `${String(id).replace(/[^\w.-]/g, '_')}.kill`) : undefined)
  const writeTimers = new Map()
  const writeSnapshot = (job) => {
    const path = snapshotPath(job.id)
    if (!path || !jobs.has(job.id)) return
    try {
      mkdirSync(dir, { recursive: true })
      const output = outputTail(job.output, JOB_SNAPSHOT_OUTPUT)
      writeState(path, {
        view: view(job, output), output: output.toString(), outputTotal: job.outputTotal,
        outputUnit: 'utf8', result: job.result ?? null, pid: process.pid,
      })
    } catch {}
  }
  // 输出追加很频繁：快照写入合并到 100ms 一次。
  const scheduleWrite = (job) => {
    if (!dir || writeTimers.has(job.id)) return
    const timer = setTimeout(() => {
      writeTimers.delete(job.id)
      writeSnapshot(job)
    }, 100)
    timer.unref?.()
    writeTimers.set(job.id, timer)
  }
  const publish = (job) => {
    if (!jobs.has(job.id)) return
    // 完整快照已包含之前追加的输出，取消排队的合并写，避免结束后又写回已移除的快照。
    clearTimeout(writeTimers.get(job.id))
    writeTimers.delete(job.id)
    writeSnapshot(job)
    for (const listener of listeners) {
      try { listener(view(job)) } catch {}
    }
    emit?.('jobs/change', [view(job)])
  }
  /** 别的进程的任务快照；跑它的进程已经退出却还没标结束的，按失败处理。 */
  const readSnapshot = (id) => {
    const path = snapshotPath(id)
    if (!path || !existsSync(path)) return undefined
    try {
      const snapshot = JSON.parse(readFileSync(path, 'utf8'))
      // 旧宿主的快照按 JS 字符串索引计数，沿用它的游标单位。
      if (snapshot.outputUnit === 'utf8') snapshot.output = Buffer.from(snapshot.output)
      const total = snapshot.outputTotal ?? snapshot.output.length
      snapshot.view.output = { total, earliest: total - snapshot.output.length }
      if (jobActive(snapshot?.view?.status) && snapshot.pid !== process.pid && !processAlive(snapshot.pid)) {
        snapshot.view = { ...snapshot.view, status: 'failed', detail: '跑这个任务的进程已经退出' }
      }
      return snapshot
    } catch {
      return undefined
    }
  }
  const remoteIds = () => {
    if (!dir || !existsSync(dir)) return []
    try {
      return readdirSync(dir).filter((name) => name.endsWith('.json')).map((name) => name.slice(0, -5)).filter((id) => !jobs.has(id))
    } catch {
      return []
    }
  }
  const allowed = (owner, caller) => !caller || !owner || caller === owner
  const find = (id, caller) => {
    const job = jobs.get(id)
    if (job) {
      if (!allowed(job.owner, caller)) throw new Error(`后台任务 ${id} 不属于 ${caller}`)
      return { local: job }
    }
    const snapshot = readSnapshot(id)
    if (!snapshot) throw new Error(`没有后台任务 ${id}`)
    if (!allowed(snapshot.view?.owner, caller)) throw new Error(`后台任务 ${id} 不属于 ${caller}`)
    return { snapshot }
  }
  const readOutput = (id, caller, from) => {
    const { local, snapshot } = find(id, caller)
    const { output, result } = local ?? snapshot
    const job = local ? view(local) : snapshot.view
    const cursor = Number(from) || 0
    const start = Math.max(0, Math.trunc(cursor) - job.output.earliest)
    const tail = Buffer.isBuffer(output) ? outputTail(output, output.length - start) : output.slice(start)
    const text = tail.toString()
    const chunks = text || from !== undefined ? [{ text }] : []
    const lossy = cursor < job.output.total - tail.length
    const response = { chunks, lossy, job }
    if (from === undefined) response.result = local ? result : result ?? undefined
    return response
  }
  const discard = (id) => {
    clearTimeout(writeTimers.get(id))
    writeTimers.delete(id)
    jobs.delete(id)
    if (dir) {
      for (const path of [snapshotPath(id), killPath(id)]) {
        try { unlinkSync(path) } catch (error) {
          if (error.code !== 'ENOENT') throw error
        }
      }
    }
  }
  // 别的进程发来的停止请求：本进程有任务在跑时每 300ms 看一次。
  let watcher
  const watchKills = () => {
    if (!dir || watcher) return
    watcher = setInterval(() => {
      let running = 0
      for (const job of jobs.values()) {
        if (job.status !== 'running') continue
        running += 1
        const path = killPath(job.id)
        if (!existsSync(path)) continue
        let reason
        try {
          reason = readFileSync(path, 'utf8') || undefined
          unlinkSync(path)
        } catch {}
        service.kill(job.id, undefined, reason)
      }
      if (!running) {
        clearInterval(watcher)
        watcher = undefined
      }
    }, JOB_POLL_MS)
    watcher.unref?.()
  }
  const service = {
    start({ kind, label, owner, outputLimitBytes = 1024 * 1024, run } = {}) {
      if (typeof run !== 'function') throw new TypeError('jobs.start 需要 run(job)')
      const limit = Math.max(0, Math.trunc(Number(outputLimitBytes)) || 0)
      const job = {
        id: randomUUID(), kind: String(kind ?? 'job'), label: String(label ?? ''), owner,
        status: 'running', startedAt: Date.now(), output: Buffer.alloc(0), outputTotal: 0, waiters: new Set(),
      }
      jobs.set(job.id, job)
      // 连续的小块输出复用写入空间；尾部空间用完才把有效内容移到新缓冲区，避免每追加一行都复制 1 MiB。
      let buffer = job.output
      let end = 0
      const context = {
        id: job.id,
        append(text) {
          if (!jobActive(job.status) || !jobs.has(job.id)) return
          const bytes = Buffer.from(String(text ?? ''))
          job.outputTotal += bytes.length
          const added = outputTail(bytes, limit)
          const kept = outputTail(job.output, Math.max(0, limit - bytes.length))
          if (end + added.length > buffer.length) {
            const capacity = Math.max(1024, kept.length + added.length, buffer.length * 2)
            buffer = Buffer.alloc(Math.min(limit + Math.min(limit, JOB_SNAPSHOT_OUTPUT), capacity))
            end = kept.copy(buffer)
          }
          const start = end - kept.length
          end += added.copy(buffer, end)
          job.output = buffer.subarray(start, end)
          scheduleWrite(job)
        },
        updateProgress(line) {
          if (!jobActive(job.status) || !jobs.has(job.id)) return
          job.progress = String(line ?? '')
          publish(job)
        },
      }
      const finish = (status, detail, result) => {
        job.status = status
        job.detail = detail
        job.result = result
        job.finishedAt = Date.now()
        for (const wake of job.waiters) wake()
        publish(job)
      }
      const fail = (error) => finish('failed', String(error?.message ?? error))
      let done
      try {
        const handle = run(context)
        job.cancel = handle?.cancel
        done = handle?.done ?? handle
      } catch (error) {
        // run 可能在报告进度后才同步失败；调用方拿不到 id，连同已发布的快照一起回收。
        fail(error)
        discard(job.id)
        throw error
      }
      Promise.resolve(done).then((outcome) => {
        const status = job.status === 'stopping' ? 'killed' : outcome?.status ?? 'completed'
        finish(status, outcome?.detail, outcome?.result)
      }, fail)
      publish(job)
      watchKills()
      return job.id
    },
    list(caller) {
      const local = [...jobs.values()].filter((job) => allowed(job.owner, caller)).map((job) => view(job))
      const remote = remoteIds().map(readSnapshot).filter((snapshot) => snapshot?.view && allowed(snapshot.view.owner, caller)).map((snapshot) => snapshot.view)
      return [...local, ...remote]
    },
    get: (id, caller) => {
      const found = find(id, caller)
      return found.local ? view(found.local) : found.snapshot.view
    },
    read: (id, caller) => readOutput(id, caller),
    readAt: (id, from, caller) => readOutput(id, caller, from ?? 0),
    kill(id, caller, reason) {
      const found = find(id, caller)
      if (found.local) {
        const job = found.local
        if (job.status !== 'running') return 'already-finished'
        job.status = 'stopping'
        try { job.cancel?.(reason) } catch {}
        publish(job)
        return 'requested'
      }
      if (found.snapshot.view.status !== 'running') return 'already-finished'
      // 任务在别的进程里：写停止请求，由跑它的进程接手。
      try {
        writeFileSync(killPath(id), String(reason ?? ''))
      } catch {}
      return 'requested'
    },
    async wait(id, timeoutMs, caller, signal) {
      const found = find(id, caller)
      const deadline = Date.now() + Math.max(0, Number(timeoutMs) || 0)
      for (;;) {
        const current = found.local ? view(found.local) : (readSnapshot(id) ?? found.snapshot).view
        const remaining = deadline - Date.now()
        if (!jobActive(current.status) || remaining <= 0 || signal?.aborted) return current
        let wake, timer
        try {
          await new Promise((resolve) => {
            wake = resolve
            timer = setTimeout(wake, found.local ? remaining : Math.min(JOB_POLL_MS, remaining))
            found.local?.waiters.add(wake)
            signal?.addEventListener?.('abort', wake, { once: true })
            if (signal?.aborted) wake()
          })
        } finally {
          clearTimeout(timer)
          found.local?.waiters.delete(wake)
          signal?.removeEventListener?.('abort', wake)
        }
        if (found.local) return view(found.local)
      }
    },
    remove(id, caller) {
      const found = find(id, caller)
      if (found.snapshot && jobActive(found.snapshot.view.status)) {
        throw new Error(`后台任务 ${id} 仍在其他宿主运行，请先停止并等待任务结束`)
      }
      discard(id)
    },
    events: {
      subscribe(filter, listener) {
        listeners.add(listener)
        return () => listeners.delete(listener)
      },
    },
  }
  return service
}

// ---------------------------------------------------------------------------
// workspaceRegistry：按 Codex 会话的工作目录归出来的工作区（只读）
// ---------------------------------------------------------------------------

export function createWorkspaceRegistry() {
  let cache = []
  let loaded = null
  const refresh = async () => {
    const sessions = (await hostCall('sessionQuery', 'listSessions', { limit: 500 })) ?? []
    const byPath = new Map()
    for (const session of sessions) {
      if (!session?.cwd) continue
      const item = byPath.get(session.cwd) ?? { id: session.cwd, path: session.cwd, title: session.cwd.split(/[\\/]/).filter(Boolean).pop() ?? session.cwd, createdAt: Infinity, updatedAt: 0, sessionIds: [] }
      item.sessionIds.push(session.id)
      item.createdAt = Math.min(item.createdAt, Number(session.createdAt) || 0)
      item.updatedAt = Math.max(item.updatedAt, Number(session.updatedAt) || 0)
      byPath.set(session.cwd, item)
    }
    cache = [...byPath.values()].map((item) => Object.freeze({ ...item, async status() { return existsSync(item.path) ? 'ok' : 'missing-dir' } }))
    return cache
  }
  const ensure = () => (loaded ??= refresh().catch(() => cache))
  const readOnly = (name) => async () => {
    throw new Error(`workspaceRegistry.${name} 在 Codex++ 里不可用：工作区由 Codex 的会话目录归出来，是只读的`)
  }
  void ensure()
  return {
    list: () => cache,
    get: (id) => cache.find((item) => item.id === id),
    async refresh() {
      loaded = null
      return ensure()
    },
    async resolveByPath(path) {
      await ensure()
      return cache.find((item) => item.path === path)
    },
    archivedSessionIds: [],
    pinnedSessionIds: [],
    create: readOnly('create'),
    delete: readOnly('delete'),
    insertBefore: readOnly('insertBefore'),
    archiveSession: readOnly('archiveSession'),
    unarchiveSession: readOnly('unarchiveSession'),
    pinSession: readOnly('pinSession'),
    unpinSession: readOnly('unpinSession'),
  }
}

// ---------------------------------------------------------------------------
// 小服务：storage、spillStore、shellEnv、sessionTitle、tokenMeter、sessionTelemetry
// ---------------------------------------------------------------------------

/** dsh 的 storage：按形态挂载存储设施；domain 形态就是本插件的 storageDomain。 */
export function createStorage(domain) {
  const forms = new Map([['domain', domain]])
  return {
    backend: Object.freeze({}),
    mount(form, facility) {
      const key = String(form)
      const previous = forms.get(key)
      forms.set(key, facility)
      return () => {
        if (forms.get(key) !== facility) return
        if (previous === undefined) forms.delete(key)
        else forms.set(key, previous)
      }
    },
    form: (form) => forms.get(String(form)),
    get domain() {
      return forms.get('domain')
    },
  }
}

/** 大段工具输出落盘（dsh 的 spillStore）：写到插件数据目录，返回模型能照着去读的位置。 */
export function createSpillStore(dataDir) {
  return {
    async saveText(input = {}) {
      if (!dataDir) throw new Error('spillStore 需要插件数据目录（只在 Codex++ 起的插件进程里可用）')
      const owner = String(input.owner?.sessionId ?? 'unknown').replace(/[^\w.-]/g, '_')
      const name = String(input.suggestedName ?? 'output.txt').replace(/[^\w.-]/g, '_').slice(0, 80) || 'output.txt'
      const dir = join(dataDir, 'spill', owner)
      mkdirSync(dir, { recursive: true })
      const path = join(dir, `${randomUUID().slice(0, 8)}-${name}`)
      const content = String(input.content ?? '')
      await writeFile(path, content)
      return freeze({ locator: path, bytes: Buffer.byteLength(content), retrievalHint: `完整内容已保存到 ${path}，需要时读这个文件` })
    },
  }
}

/** bash 环境变量贡献者登记处（dsh 的 shellEnv）。Codex 自己的 shell 不读它；本宿主的 shell / subprocess 服务会带上。 */
export function createShellEnv() {
  const contributors = new Set()
  return {
    register(contributor) {
      if (!contributor || typeof contributor.resolve !== 'function') return () => {}
      contributors.add(contributor)
      return () => contributors.delete(contributor)
    },
    collect(execution) {
      const env = {}
      for (const contributor of contributors) {
        try {
          Object.assign(env, contributor.resolve(execution) ?? {})
        } catch (error) {
          console.error(`[dsh-host] shellEnv 贡献者失败：${error?.message ?? error}`)
        }
      }
      return freeze(env)
    },
    list: () => [...contributors].flatMap((contributor) => (Array.isArray(contributor.variables) ? contributor.variables : [])),
  }
}

/** 会话标题（dsh 的 sessionTitle）：改名经 Codex++ 改 Codex 会话的名字；自动生成标题交给 Codex 自己。 */
export function createSessionTitle() {
  const titles = new Map()
  return {
    get: (session) => titles.get(session?.id),
    rename(session, title) {
      const text = String(title ?? '').trim()
      if (!text) throw new Error('标题不能为空')
      const snapshot = freeze({ title: text, source: 'manual', updatedAt: Date.now() })
      titles.set(session?.id, snapshot)
      void hostCall('sessions', 'rename', { id: session?.id, name: text }).catch((error) => {
        console.error(`[dsh-host] 会话改名转给 Codex 失败：${error?.message ?? error}`)
      })
      return snapshot
    },
    refresh: async (session) => titles.get(session?.id),
    register: () => () => Promise.resolve(),
  }
}

/** 估算 token（dsh 的 tokenMeter）：按会话镜像里的消息字数粗估（约 4 个字符一个 token），不是模型的真实计数。 */
export function createTokenMeter() {
  const estimate = (text) => Math.ceil(String(text ?? '').length / 4)
  const estimateMessage = (message) => estimate(messageText(message))
  return {
    estimateMessage,
    measure(session) {
      const nodes = (session?.events ?? [])
        .filter((event) => MESSAGE_EVENTS.has(event.type))
        .map((event) => {
          const tokens = estimateMessage(event.type === 'user/message' ? event.data : event.data?.message)
          return freeze({ seq: event.seq, tokens, heuristicTokens: tokens })
        })
      const total = nodes.reduce((sum, node) => sum + node.tokens, 0)
      return freeze({ logRevision: session?.seq ?? 0, baseline: { kind: 'heuristic' }, surfaceDeltaTokens: 0, totalTokens: total, surfaceTokens: total, nodes })
    },
  }
}

/** 会话遥测（dsh 的 sessionTelemetry）：Codex++ 不上报，记录直接丢弃。 */
export function createSessionTelemetry() {
  return { sharing: 'disabled', emit() {}, flush() {}, async shutdown() {} }
}


// ---------------------------------------------------------------------------
// 近似实现的运行时服务：planMode、goals、subagents（Codex 的 agent 循环不在 Codex++ 手里，按钩子与会话写入近似）
// ---------------------------------------------------------------------------

/** 计划模式下 Codex 里拒绝的写类工具。 */
export const PLAN_MODE_WRITE_TOOLS = new Set(['apply_patch', 'Edit', 'Write', 'MultiEdit', 'NotebookEdit', 'write_file', 'edit_file'])

/**
 * 计划模式（dsh 的 planMode）：按 agent 记开关。开着时 PreToolUse 拒绝写类工具（bridge 负责），
 * 切换时往 agent 排一条说明，让模型知道现在只该出计划。
 */
export function createPlanMode() {
  const states = new WeakMap()
  return {
    states,
    get: (agent) => ({ active: states.get(agent) === true }),
    set(agent, active) {
      if (!agent || typeof agent !== 'object') return 'cancelled'
      const next = active === true
      if ((states.get(agent) === true) === next) return 'noop'
      states.set(agent, next)
      agent.inject?.(userMessage(next
        ? '计划模式已开启：先给出完整计划，不要修改文件；需要动手时等用户确认后再关闭计划模式。'
        : '计划模式已关闭：可以按计划修改文件了。', { kind: 'plan-mode' }))
      return 'committed'
    },
  }
}

/**
 * 目标（dsh 的 goals）：按 agent 记一个目标。目标处于 active 时，Codex 每轮要停下（Stop 钩子）就要求它继续推进，
 * 直到插件 complete / block / pause / clear，或连续推进次数到上限（默认 8 次，避免停不下来）。
 */
export function createGoals({ maxRounds = 8, emit = () => {} } = {}) {
  const goals = new WeakMap()
  const announce = (agent, operation, goal) => emit('goal/changed', [{ agent, change: { kind: 'goal/change', version: 1, operation, ...(operation === 'clear' ? { cleared: { id: goal?.id } } : { goal: freeze({ ...goal }) }) } }])
  const view = (goal) => (goal ? freeze({ ...goal }) : undefined)
  const require = (agent) => {
    const goal = goals.get(agent)
    if (!goal) throw new Error('这个 agent 没有目标')
    return goal
  }
  const set = (agent, patch, operation = 'edit') => {
    const goal = { ...require(agent), ...patch, updatedAt: Date.now() }
    goals.set(agent, goal)
    announce(agent, operation, goal)
    return view(goal)
  }
  return {
    get: (agent) => view(goals.get(agent)),
    create(agent, request = {}) {
      const objective = String(request.objective ?? request.text ?? request.title ?? '').trim()
      if (!objective) throw new Error('目标需要 objective')
      const goal = { id: randomUUID(), objective, status: 'active', rounds: 0, createdAt: Date.now(), updatedAt: Date.now() }
      goals.set(agent, goal)
      announce(agent, 'create', goal)
      return view(goal)
    },
    edit: (agent, _ref, request = {}) => set(agent, request.objective ? { objective: String(request.objective) } : {}),
    pause: (agent) => set(agent, { status: 'paused' }, 'pause'),
    resume: (agent) => set(agent, { status: 'active', rounds: 0 }, 'resume'),
    complete: (agent) => set(agent, { status: 'complete' }, 'complete'),
    block: (agent, _ref, reason) => set(agent, { status: 'blocked', reason: typeof reason === 'string' ? reason : reason?.text ?? '' }, 'block'),
    disarm(agent) {
      const goal = goals.get(agent)
      goals.delete(agent)
      return view(goal)
    },
    clear(agent) {
      const goal = require(agent)
      goals.delete(agent)
      announce(agent, 'clear', goal)
      return { id: goal.id }
    },
    /** Stop 钩子里调用：目标还在推进且没到上限时给出要求继续的话，否则 undefined。 */
    nudge(agent) {
      const goal = goals.get(agent)
      if (!goal || goal.status !== 'active') return undefined
      if (goal.rounds >= maxRounds) {
        goals.set(agent, { ...goal, status: 'paused', reason: `连续推进 ${maxRounds} 次后暂停` })
        return undefined
      }
      goals.set(agent, { ...goal, rounds: goal.rounds + 1 })
      return `目标还没完成，继续推进：${goal.objective}`
    },
  }
}

/**
 * 子 agent（dsh 的 subagents）：在 Codex++ 里新建一个 Codex 会话跑子任务，等它这一轮结束再取最后一条回复。
 * 不是 Codex 原生的子 agent 树；provider 只有 codex，不能注册别的 provider。
 */
export function createSubagents({ emit = () => {}, pollMs = 1500, timeoutMs = 15 * 60 * 1000 } = {}) {
  const runs = new Map()
  const finished = async (sessionId, signal) => {
    const started = Date.now()
    while (Date.now() - started < timeoutMs) {
      if (signal?.aborted) throw signal.reason ?? new Error('aborted')
      const read = await hostCall('sessionQuery', 'readSession', { id: sessionId }).catch(() => null)
      const events = Array.isArray(read?.events) ? read.events : []
      const last = events.findLast?.((event) => event?.type === 'turn/complete' || event?.type === 'turn/aborted')
      if (last) {
        const reply = events.findLast((event) => event?.type === 'assistant/message')
        return { aborted: last.type === 'turn/aborted', text: String(reply?.data?.text ?? '') }
      }
      await new Promise((resolve) => setTimeout(resolve, pollMs))
    }
    throw new Error('子 agent 超时没有结束')
  }
  const service = {
    list: () => ['codex'],
    getProvider: (name) => (name === 'codex' ? { name: 'codex' } : undefined),
    registerProvider() {
      throw new Error('Codex++ 里子 agent 只能跑在 Codex 会话上，不能注册别的 provider')
    },
    resolveMaxDepth: () => 1,
    async start(name, request = {}) {
      if (name && name !== 'codex') throw new Error(`没有子 agent provider ${name}`)
      const prompt = String(request.prompt ?? request.task ?? request.message ?? '').trim()
      if (!prompt) throw new Error('子 agent 需要 prompt')
      const created = await hostCall('sessions', 'create', { input: prompt, options: request.cwd ? { cwd: request.cwd } : {} })
      const sessionId = String(created?.thread?.id ?? '')
      if (!sessionId) throw new Error('Codex 没有返回子会话的 id')
      const runId = randomUUID()
      const parent = request.parent?.session?.id ?? request.parentSessionId
      emit('subagent/start', [{ runId, provider: 'codex', id: sessionId, local: true, agentType: request.agentType }])
      const done = finished(sessionId, request.signal).then((result) => {
        emit('subagent/end', [{ runId, provider: 'codex', id: sessionId, local: true, stopReason: result.aborted ? 'interrupted' : 'completed', lastAssistantMessage: [{ type: 'text', text: result.text }] }])
        return result
      })
      const run = { runId, sessionId, parent, provider: 'codex', wait: () => done }
      runs.set(runId, run)
      return run
    },
    async prompt(request = {}, signal) {
      const run = await service.start('codex', { ...request, signal })
      const result = await run.wait()
      return { runId: run.runId, sessionId: run.sessionId, content: [{ type: 'text', text: result.text }] }
    },
    async listChildren(parentSessionId) {
      return [...runs.values()].filter((run) => run.parent === parentSessionId).map((run) => ({ sessionId: run.sessionId, runId: run.runId, provider: 'codex' }))
    },
    async listDescendants(rootSessionId) {
      return service.listChildren(rootSessionId)
    },
    interrupt(targetSessionId) {
      void hostCall('sessions', 'interrupt', { id: targetSessionId }).catch(() => {})
    },
    async sendMessage(_sender, targetId, content) {
      const text = messageText({ content })
      await hostCall('sessions', 'steer', { id: targetId, input: text }).catch(() => hostCall('sessions', 'startTurn', { id: targetId, input: text }))
      return randomUUID()
    },
  }
  return service
}

// ---------------------------------------------------------------------------
// 附件、文件引用：本机实现
// ---------------------------------------------------------------------------

export class AttachmentError extends Error {
  constructor(message, code = 'ATTACHMENT_ERROR') {
    super(message)
    this.name = 'AttachmentError'
    this.code = code
  }
}

const IMAGE_TYPES = new Set(['image/png', 'image/jpeg', 'image/gif', 'image/webp'])
const MAX_ATTACHMENT_BYTES = 20 * 1024 * 1024

/** 附件（dsh 的 attachments）：存在插件数据目录的 attachments/ 下，引用里带 id、类型与大小。 */
export function createAttachments(dataDir) {
  const root = dataDir ? join(dataDir, 'attachments') : undefined
  const pathOf = (id) => {
    if (!root) throw new AttachmentError('附件需要插件数据目录（只在 Codex++ 起的插件进程里可用）', 'NO_STORE')
    if (!/^[\w-]+$/.test(String(id))) throw new AttachmentError(`附件 id 不合法：${id}`, 'INVALID_ID')
    return join(root, String(id))
  }
  const store = async (data, meta) => {
    const bytes = data instanceof Uint8Array ? data : new Uint8Array(data ?? [])
    if (bytes.byteLength > MAX_ATTACHMENT_BYTES) throw new AttachmentError('附件超过 20 MiB', 'TOO_LARGE')
    const id = randomUUID()
    mkdirSync(root ?? pathOf('x'), { recursive: true })
    await writeFile(pathOf(id), bytes)
    await writeFile(`${pathOf(id)}.json`, JSON.stringify(meta))
    return { attachmentId: id, bytes: bytes.byteLength, ...meta }
  }
  const service = {
    async validateImage(input) {
      if (!IMAGE_TYPES.has(input?.mediaType)) throw new AttachmentError(`不支持的图片类型 ${input?.mediaType}`, 'UNSUPPORTED_TYPE')
      if ((input?.data?.byteLength ?? 0) > MAX_ATTACHMENT_BYTES) throw new AttachmentError('图片超过 20 MiB', 'TOO_LARGE')
    },
    async saveImage(input) {
      await service.validateImage(input)
      return store(input.data, { kind: 'image', mediaType: input.mediaType, ...(input.name ? { name: input.name } : {}) })
    },
    async saveImages(inputs) {
      return Promise.all((inputs ?? []).map((input) => service.saveImage(input)))
    },
    async readImage(ref) {
      return { ref, data: new Uint8Array(await readFile(pathOf(ref.attachmentId))) }
    },
    async readImageRequest(ref) {
      const { data } = await service.readImage(ref)
      return { mediaType: ref.mediaType, data: Buffer.from(data).toString('base64') }
    },
    async saveFile(input) {
      return store(input?.data, { kind: 'file', name: String(input?.name ?? 'file'), ...(input?.mediaType ? { mediaType: input.mediaType } : {}) })
    },
    async saveFileStream(input) {
      const chunks = []
      for await (const chunk of input?.stream ?? []) chunks.push(Buffer.from(chunk))
      return service.saveFile({ ...input, data: new Uint8Array(Buffer.concat(chunks)) })
    },
    async admitEncodedFile(input) {
      return service.saveFile({ name: input?.name, mediaType: input?.mediaType, data: new Uint8Array(Buffer.from(String(input?.data ?? ''), 'base64')) })
    },
    async admitPromptContent(content) {
      return [...(content ?? [])]
    },
    async *readFileStream(ref) {
      yield new Uint8Array(await readFile(pathOf(ref.attachmentId)))
    },
    imageHostPath: (ref) => (root ? pathOf(ref.attachmentId) : undefined),
    fileHostPath: (ref) => (root ? pathOf(ref.attachmentId) : undefined),
    isAttachmentError: (error) => error instanceof AttachmentError,
  }
  return service
}

/**
 * 文件引用（dsh 的 fileReferences）：在 agent 的工作目录（没有就是进程目录）下按名字找文件，
 * 跳过 node_modules / .git 等，最多扫 4 层、2000 项。
 */
export function createFileReferences() {
  const SKIP = new Set(['node_modules', '.git', 'dist', 'target', '.next', '.venv', '__pycache__'])
  // 对外报的路径统一成正斜杠：Windows 上 join 出来是反斜杠，和 `@notes/readme.md` 这种引用写法对不上，
  // 插件拿去拼提示词、往上报引用都会带出两套分隔符。
  const toPosix = (value) => (sep === '\\' ? value.split('\\').join('/') : value)
  return {
    async list(agent, query, signal) {
      const base = agent?.session?.cwd || process.cwd()
      const needle = String(query ?? '').toLowerCase()
      const found = []
      let visited = 0
      const walk = async (dir, depth) => {
        if (depth > 4 || visited > 2000 || found.length >= 50 || signal?.aborted) return
        let entries
        try {
          entries = await readdir(dir, { withFileTypes: true })
        } catch {
          return
        }
        for (const entry of entries) {
          if (visited++ > 2000 || found.length >= 50) return
          if (SKIP.has(entry.name) || entry.name.startsWith('.')) continue
          const full = join(dir, entry.name)
          const rel = toPosix(full.slice(base.length + 1))
          if (!needle || rel.toLowerCase().includes(needle)) found.push({ path: rel, kind: entry.isDirectory() ? 'directory' : 'file' })
          if (entry.isDirectory()) await walk(full, depth + 1)
        }
      }
      await walk(base, 0)
      return found
    },
  }
}
