import assert from 'node:assert/strict'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, before, test } from 'node:test'
import { Host } from './host.mjs'
import { createSessionQuery, mapCodexEvents, SessionMirror } from './services.mjs'

// sharedServices 会预取工作区；即使在 Codex++ 里跑也不能触碰真实宿主。
const exe = process.env.CODEX_PLUS_HOST_EXE
before(() => { delete process.env.CODEX_PLUS_HOST_EXE })
after(() => { if (exe !== undefined) process.env.CODEX_PLUS_HOST_EXE = exe })

const log = (...rows) => rows.map(([type, data, time], seq) => ({ type, data, seq, time: time ?? 100 + seq }))
const last = { input_tokens: 100, cached_input_tokens: 60, cache_write_input_tokens: 10, output_tokens: 5, reasoning_output_tokens: 2 }
const count = (total) => ['token/usage', { last, total: { total_tokens: total }, contextWindow: 500 }]
const usage = { uncachedInputTokens: 30, cacheReadTokens: 60, cacheWriteTokens: 10, outputTokens: 5 }
const events = log(['assistant/message', { text: 'response' }], count(105))
const mirror = () => new SessionMirror({ emit() {} })

test('按请求归并推理、正文与并行调用，token_count 在结果前后均能关联到对应 step', () => {
  const mapped = mapCodexEvents(log(
    ['turn/start', { turn: 't', model: 'first' }], ['assistant/reasoning', { text: 'thinking' }],
    ['assistant/message', { id: 'a', text: 'hello' }], ['tool/call', { callId: '1', name: 'read', input: '{}' }],
    ['tool/call', { callId: '2', name: 'read', input: '{}' }], ['tool/result', { callId: '2', output: 'two' }], count(105),
    ['tool/result', { callId: '1', output: 'one' }], count(105), ['assistant/message', { id: 'b', text: 'next' }],
    count(105), count(210), ['turn/complete', {}],
  ), { model: 'fallback' })
  const replies = mapped.filter(e => e.type === 'assistant/message')
  assert.deepEqual(replies.map(e => [e.data.message.id, e.data.step, e.data.usage?.inputTokens]), [['a', 1, 30], ['b', 2, 30]])
  assert.deepEqual(replies[0].data.message.content.map(block => block.type), ['reasoning', 'text', 'tool-call', 'tool-call'])
  assert.equal(replies[0].data.usage.reasoningTokens, 2)
  assert.deepEqual(mapped.filter(e => e.type.startsWith('tool/')).map(e => e.data.step), [1, 1, 1, 1])
  assert.equal(mapped.find(e => e.type === 'request/header').data.header.config.model, 'first')
  assert.deepEqual(mapped.map(e => e.seq), mapped.map((_, i) => i))
  assert.ok(Object.isFrozen(replies[0].data.message.content))
})

test('仅累计有效的 last；相同 last 的新请求、缺失计数和重复累计快照互不串账', async () => {
  const rows = log(
    ['assistant/message', { text: 'one' }], count(105), count(105),
    ['assistant/message', { text: 'two' }], count(210),
    ['assistant/message', { text: 'unknown' }], ['token/usage', { total: { total_tokens: 9999 } }],
    ['assistant/message', { text: 'bad' }], ['token/usage', { last: { input_tokens: -1, output_tokens: '10' } }],
    ['assistant/message', { text: 'missing' }], ['turn/aborted', {}],
  )
  const m = mirror()
  const api = createSessionQuery(m, { query: async () => ({ session: { id: 's' }, events: rows }) })
  const read = await api.observeSession('s')
  assert.deepEqual(read.events.filter(e => e.type === 'assistant/message').map(e => Object.hasOwn(e.data, 'usage')), [true, true, false, false, false])
  assert.deepEqual(read.projections.values.tokenUsage, { uncachedInputTokens: 60, cacheReadTokens: 120, cacheWriteTokens: 20, outputTokens: 10 })
  assert.equal(read.source, 'prepared')
  assert.equal(m.sessions.size, 0)
  assert.equal((await api.observeSession('s', { projectionMode: 'none' })).projections, undefined)
})

test('跨轮迟到的计数不覆盖当前请求；无 total 时相同 last 能分别记录', () => {
  const rows = log(
    ['turn/start', { turn: 'old' }], ['assistant/message', { text: 'unknown' }], ['turn/aborted', {}],
    ['turn/start', { turn: 'new' }], ['assistant/message', { text: 'first' }],
    ['token/usage', { turn: 'old', last: { input_tokens: 999, output_tokens: 999 } }],
    ['token/usage', { turn: 'new', last }], ['assistant/message', { text: 'second' }], ['token/usage', { turn: 'new', last }],
  )
  assert.deepEqual(mapCodexEvents(rows).filter(e => e.type === 'assistant/message').map(e => e.data.usage?.inputTokens), [undefined, 30, 30])
})

test('工具元数据按条目合并；不回传命令、输出，也不把失败推断为成功', () => {
  const activity = mapCodexEvents(log(
    ['tool/item', { itemId: 'x', itemType: 'CommandExecution', status: 'failed', exitCode: 1, command: 'private', output: 'private' }],
    ['item/timing', { itemId: 'x', startedAtMs: 101, completedAtMs: 135, durationMs: 34 }],
    ['item/timing', { itemId: 'x', startedAtMs: 101, completedAtMs: 135, durationMs: 34 }],
  ))
  assert.equal(activity.length, 1)
  assert.equal(activity[0].type, 'codex/activity')
  assert.deepEqual(activity[0].data, { turn: 0, itemId: 'x', itemType: 'CommandExecution', status: 'failed', exitCode: 1, startedAtMs: 101, completedAtMs: 135, durationMs: 34 })
})

test('搜索分页仍返回工具调用本身，不让同条映射出的助手消息挡住命中项', async () => {
  const api = createSessionQuery(mirror(), { query: async (method, params) => {
    assert.equal(method, 'searchEvents')
    assert.deepEqual(params, { query: 'read', limit: 1, cursor: '5', sessionId: 's' })
    return { items: [{ sessionId: 's', event: { type: 'tool/call', seq: 9, data: { callId: 'a', name: 'read' } } }], nextCursor: '6' }
  } })
  const page = await api.searchEvents({ query: 'read', limit: 1, cursor: '5', sessionFilters: [{ kind: 'id', values: ['s'] }] })
  assert.equal(page.items[0].event.type, 'tool/call')
  assert.equal(page.items[0].event.data.callId, 'a')
  assert.equal(page.nextCursor, '6')
})

test('父子链和投递来源保留；只把真实委派和终态映射到编队，不把排队当送达', async () => {
  const source = { kind: 'agent-message', senderSessionId: 'root', recipientSessionId: 'child' }
  const session = { id: 'child', parentId: 'root', agentNickname: 'Reviewer', agentRole: 'worker', origin: 'subagent', model: 'test', preview: 'private' }
  const rows = log(
    ['user/message', { text: 'task', source }],
    ['agent/delegation', { from: 'child', to: 'worker', mode: 'continuable', label: 'Worker', text: 'inspect' }],
    ['agent/delegation', { from: 'child', to: '', mode: 'continuable' }],
    ['agent/message', { from: 'child', to: 'worker', status: 'queued' }],
    ['agent/status', { from: 'worker', to: 'child', status: 'running' }],
    ['agent/status', { from: 'worker', to: 'child', status: 'errored' }],
  )
  const api = createSessionQuery(mirror(), { query: async () => ({ session, events: rows }) })
  const { header, events } = await api.observeSession('child')
  assert.equal(header.parentId, 'root')
  assert.equal(header.agentNickname, 'Reviewer')
  assert.equal(header.agentRole, 'worker')
  assert.equal(header.preview, undefined)
  assert.deepEqual(events.map(e => e.type), ['user/message', 'subagent/catalog', 'user/message'])
  assert.deepEqual(events[0].data.source, source)
  assert.deepEqual(events[1].data, { childId: 'worker', childCreatedAt: 101, mode: 'continuable', name: 'Worker', label: 'inspect' })
  assert.equal(events[2].data.source.kind, 'subagent-settled')
  assert.equal(events[2].data.source.status, 'errored')
  assert.equal(events[2].data.source.senderSessionId, 'worker')
})

test('临时合并历史和实时镜像，保留领域事件、同毫秒新工具、下一轮同文输入并保持镜像原样', async () => {
  const m = mirror()
  const live = m.ensure('s')
  const rows = log(['turn/start', {}], ['user/message', { text: 'again' }], ['tool/call', { callId: 'a' }], count(105), ['turn/complete', {}])
  live.events = log(['turn/start', { turn: 1 }], ['user/message', { content: [{ type: 'text', text: 'again' }] }],
    ['todo/write', { task: 1 }], ['tool/call', { callId: 'a' }, 104], ['turn/end', { turn: 1 }, 105],
    ['turn/start', { turn: 2 }, 105], ['user/message', { content: [{ type: 'text', text: 'again' }] }, 105],
    ['tool/call', { callId: 'b' }, 105])
  const original = structuredClone(live.events)
  const api = createSessionQuery(m, { query: async () => ({ session: { id: 's' }, events: rows }) })
  m.projections.set('count', { init: () => 0, apply: n => n + 1 })
  const result = await api.observeSession('s')
  assert.equal(result.source, 'live')
  assert.deepEqual(result.events.filter(e => e.type === 'tool/call').map(e => e.data.callId), ['a', 'b'])
  assert.equal(result.events.filter(e => e.type === 'user/message').length, 2)
  assert.equal(result.events.filter(e => e.type === 'turn/end').length, 1)
  assert.equal(result.events.filter(e => e.type === 'todo/write').length, 1)
  assert.equal(result.projections.asOfSeq, result.cursor)
  assert.equal(result.projections.values.count, result.events.length)
  assert.deepEqual(result.projections.values.tokenUsage, usage)
  assert.deepEqual(live.events, original)
  assert.equal(Object.isFrozen(live.events), false)
})

test('未结束的轮次先写入原生日志后才收到钩子，不能重复建立轮次和计量', async () => {
  const m = mirror()
  m.recordHook('UserPromptSubmit', { session_id: 's', prompt: 'prompt' })
  m.recordHook('Stop', { session_id: 's', last_assistant_message: 'response' })
  const rows = log(['turn/start', { turn: 't' }], ['user/message', { text: 'prompt' }], ['assistant/message', { text: 'response' }], count(105))
  const api = createSessionQuery(m, { query: async () => ({ session: { id: 's' }, events: rows }) })
  const read = await api.observeSession('s')
  assert.deepEqual(read.events.map(e => e.type), ['turn/start', 'user/message', 'assistant/message', 'request/context', 'turn/end'])
  assert.deepEqual(read.projections.values.tokenUsage, usage)
})

test('读取失败只回退到已有镜像，不伪造冷会话、不缓存失败或过期快照', async () => {
  const m = mirror()
  m.recordHook('UserPromptSubmit', { session_id: 's', prompt: 'live' })
  let available = false
  const api = createSessionQuery(m, { query: async (_, { id }) => {
    if (available) return { session: { id }, events }
    throw new Error('no history')
  } })
  assert.equal((await api.observeSession('s')).source, 'live')
  await assert.rejects(api.observeSession('missing'), /no history/)
  assert.equal(m.sessions.size, 1)
  available = true
  assert.deepEqual((await api.observeSession('s')).projections.values.tokenUsage, usage)
  available = false
  assert.equal((await api.observeSession('s')).projections.values.tokenUsage, undefined)
})

test('原生日志不可读时，沿用截短镜像最后一条序号作为投影游标', async () => {
  const m = mirror()
  const live = m.ensure('s')
  live.events = [{ type: 'todo/write', seq: 201, time: 1, data: {} }]
  const read = await createSessionQuery(m, { query: async () => null }).observeSession('s')
  assert.equal(read.cursor, 201)
  assert.equal(read.projections.asOfSeq, read.cursor)
  assert.equal(live.events[0].seq, 201)
})

const rpc = (host, keys = ['tokenUsage'], sessionId = 's') => host.runRpc({ channel: '/api', endpoint: '$codexpp/session-projections', payload: { keys, sessionId } })
async function plugin(t, query, inject = ['sessionQuery']) {
  const dir = await mkdtemp(join(tmpdir(), 'codexpp-dsh-usage-'))
  t.after(() => rm(dir, { recursive: true, force: true }))
  await writeFile(join(dir, 'package.json'), JSON.stringify({ name: 'demo', main: 'index.mjs' }))
  await writeFile(join(dir, 'index.mjs'), `export const inject = ${JSON.stringify(inject)}
    export function apply(ctx) { ctx.connection.rpc.handle('/demo', () => 'ok') }`)
  const host = new Host({ nativeSessionQuery: query })
  t.after(() => host.dispose())
  const report = await host.loadPackage(dir, 'demo', { skipSkills: true })
  assert.equal(report.bridge.connection, true)
  return host
}

test('RPC 限定已加载并声明 sessionQuery 的插件和 tokenUsage，拒绝读取任意插件投影', async t => {
  let reads = 0
  const query = async (method, { id }) => { reads++; assert.equal(method, 'readSession'); return { session: { id }, events } }
  const denied = await plugin(t, query, ['connection'])
  assert.equal((await rpc(denied)).ok, false)
  const host = await plugin(t, query)
  const remove = host.provideService('sessionQuery', {}, { packageKey: 'demo' })
  assert.equal((await rpc(host)).ok, false, '不能绕过同作用域的私有查询服务')
  remove()
  for (const keys of [[], ['private'], ['tokenUsage', 'private'], ['__proto__'], 'tokenUsage']) assert.equal((await rpc(host, keys)).ok, false)
  assert.equal((await rpc(host, ['tokenUsage'], '')).ok, false)
  assert.equal(reads, 0)
  host.sharedServices().sessionProjections.register({ key: 'tokenUsage', init: () => 'private', apply: state => state })
  const [a, b] = await Promise.all([rpc(host), rpc(host)])
  assert.equal(a.ok, true)
  assert.deepEqual(a.value.values, { tokenUsage: usage })
  assert.deepEqual(a, b)
  assert.equal(reads, 1)
  assert.equal(host.mirror.sessions.size, 0)
  await host.dispose()
  assert.equal((await rpc(host)).ok, false)
  assert.equal(reads, 1)
})

test('RPC 不透传查询错误或错会话数据；宿主退出后迟到的读取不能交付', async t => {
  const pending = Promise.withResolvers()
  const host = await plugin(t, async (_, { id }) => {
    if (id === 'mismatch') return { session: { id: 'other' }, events }
    if (id === 'missing') throw new Error('private')
    if (id === 'blank') return { session: { id }, events: [] }
    return pending.promise
  })
  for (const id of ['mismatch', 'missing']) {
    const response = await rpc(host, ['tokenUsage'], id)
    assert.equal(response.ok, false)
    assert.doesNotMatch(JSON.stringify(response), /private|other/)
  }
  assert.deepEqual((await rpc(host, ['tokenUsage'], 'blank')).value, { asOfSeq: -1, values: {} })
  const response = rpc(host)
  await host.dispose()
  pending.resolve({ session: { id: 's' }, events })
  assert.equal((await response).ok, false)
})
