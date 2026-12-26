// 由 dsh_plugins.rs 在测试沙箱的临时工作目录里启动。所有插件、配套包和镜像均为合成数据。
import assert from 'node:assert/strict'
import { mkdirSync, writeFileSync } from 'node:fs'
import { homedir } from 'node:os'
import { join } from 'node:path'
import { pathToFileURL } from 'node:url'

assert.ok(process.env.CODEX_PLUS_TEST_SANDBOX && homedir().startsWith(process.env.CODEX_PLUS_TEST_SANDBOX))
const bridge = pathToFileURL(process.argv[2])
const { Host } = await import(new URL('./host.mjs', bridge))
const { runCommand, runHook, requestStep, responseStream } = await import(bridge)
const root = process.cwd()
const registry = join(root, 'registry.json')
const plugins = []
const save = () => writeFileSync(registry, JSON.stringify({ plugins }))

async function install(id, apply) {
  const dir = join(root, id)
  const companion = join(root, 'extensions', 'dsh-' + id)
  mkdirSync(dir)
  mkdirSync(companion, { recursive: true })
  writeFileSync(join(dir, 'package.json'), JSON.stringify({ name: id, type: 'module', main: 'index.js' }))
  writeFileSync(join(dir, 'index.js'), 'export const apply = ' + apply.toString())
  const config = join(companion, 'dsh-bridge.json')
  writeFileSync(config, JSON.stringify({ registry, plugin: id }))
  const host = new Host()
  const report = await host.loadPackage(dir, id, { dataDir: join(root, 'inspect', id), skipSkills: true, inspect: true })
  await host.dispose()
  assert.equal(report.rows[0].status, 'compatible', JSON.stringify(report.rows))
  plugins.push({ id, enabled: true, root: dir, report })
  return config
}

const config = await install('sender', (ctx) => {
  const stats = { posts: [], ends: [], active: 0, aborted: 0 }
  let late
  const flow = () => ctx.waterfall('test/flow', () => 'end')
  ctx.on('test/sender', () => 'sender')
  ctx.on('ready', async () => {
    stats.ready = await ctx.serial('test/ask')
    stats.reflected = await ctx.serial('test/reflected')
    await ctx.parallel('test/notify')
    stats.initial = await flow()
    stats.stopped = await ctx.waterfall('test/stop', () => 'unexpected') === undefined
  })
  ctx.commands.register({ name: 'stats', async handler() {
    await late
    return { kind: 'success', text: JSON.stringify(stats) }
  } })
  ctx.commands.register({ name: 'flow', async handler() {
    return { kind: 'success', text: await flow() }
  } })
  ctx.on('agent/pre-step', ({ agent, turn, messages }, next) => {
    const message = messages[0]
    switch (message?.content[0].text) {
      case 'repeat':
        if (turn === 2) return { kind: 'enter', messages: ['second'] }
        break
      case 'remove':
        if (turn === 2) return { kind: 'enter', messages: [] }
        break
      case 'edit':
        return { kind: 'enter', messages: [{ ...message, content: [{ type: 'text', text: 'edited' }] }, 'extra'] }
      case 'mutate':
        message.content[0].text = 'mutated'
        break
      case 'late':
        late = new Promise((resolve) => setImmediate(() => { agent.inject('delayed'); resolve() }))
        break
    }
    return next()
  })
  ctx.on('tools/pre-execute', (exec, next) => { exec.deferContext('pre'); return next() })
  ctx.on('tools/execute', (exec, next) => {
    exec.deferContext('during')
    exec.agent.inject('injected')
    if (exec.name === 'substitute') return { content: [{ type: 'text', text: 'replacement' }] }
    return next()
  })
  ctx.on('tools/post-execute', async (exec, result, next) => {
    stats.posts.push([exec.agent.id, exec.callId])
    if (exec.agent.id === 'parallel') await new Promise((resolve) => setImmediate(resolve))
    if (result.value === 'rewrite') return { kind: 'accept', value: 'changed' }
    return next()
  })
  ctx.on('agent/assistant-stream', ({ frame }) => {
    if (frame.type === 'end') stats.ends.push([frame.outcome.kind, frame.index])
  })
  ctx.on('llm/stream', async function* (options, next) {
    stats.active++
    let failAtEnd = false
    let deferred
    try {
      for await (const chunk of next()) {
        if (chunk.type !== 'text-delta') { yield chunk; continue }
        if (chunk.text === 'drop') continue
        if (chunk.text === 'fail') throw Error('iteration failed')
        if (chunk.text === 'tail') failAtEnd = true
        if (chunk.text === 'delay') {
          deferred = { ...chunk, text: 'DELAY' }
          continue
        }
        yield { ...chunk, text: chunk.text.toUpperCase() }
      }
      if (failAtEnd) throw Error('flush failed')
      if (deferred) yield deferred
    } finally {
      stats.active--
      if (options.signal.aborted) stats.aborted++
    }
  })
})
await install('receiver', (ctx) => {
  let notified = false
  ctx.on('test/ask', () => 'online')
  ctx.on('ready', async () => {
    const sender = await ctx.serial('test/sender')
    ctx.on('test/reflected', () => sender)
  })
  ctx.on('test/stop', () => undefined)
  ctx.on('test/notify', () => { notified = true })
  ctx.on('test/flow', async (next) => notified ? 'receiver-' + await next() : 'missed')
})
await install('later', (ctx) => {
  ctx.on('test/flow', async (next) => 'later-' + await next())
})
save()
const mirror = join(root, 'data', 'sender', 'mirror')
mkdirSync(mirror, { recursive: true })
writeFileSync(join(mirror, 'post-decisions.json'), JSON.stringify({ legacy: 'wrong-session' }))
writeFileSync(join(mirror, 'prompt-rewrites.json'), JSON.stringify({ old: [{ original: 'legacy', replacement: [] }] }))

const stats = async () => JSON.parse((await runCommand(config, 'stats')).text)
const hook = (session_id, event, payload) => runHook(config, event, { session_id, ...payload })
const submit = (session, prompt) => hook(session, 'UserPromptSubmit', { prompt })
const step = async (session, input) => {
  const body = { prompt_cache_key: session, input }
  return (await requestStep(config, body, { step: { firstStep: true } }))?.input ?? input
}
const user = (text, id) => ({ role: 'user', type: 'message', id, content: [{ type: 'input_text', text }] })
const texts = (input) => input.map((item) => item.content[0].text)
const tool = (call_id, output) => ({ type: 'function_call_output', call_id, output })

const started = await stats()
assert.equal(started.ready, 'online')
assert.equal(started.reflected, 'sender')
assert.equal(started.initial, 'receiver-later-end')
assert.equal(started.stopped, true)
plugins[1].enabled = false
save()
assert.equal((await runCommand(config, 'flow')).text, 'later-end')
plugins[2].disabledRows = ['later']
save()
assert.equal((await runCommand(config, 'flow')).text, 'end')
assert.deepEqual(texts(await step('old', [user('legacy')])), ['legacy'])
assert.equal((await step('old', [tool('legacy', 'normal')]))[0].output, 'normal')

for (const session of ['ids', 'anonymous', 'remove']) {
  const prompt = session === 'remove' ? 'remove' : 'repeat'
  const past = []
  for (let i = 1; i <= 3; i++) {
    await submit(session, prompt)
    past.push(user(prompt, session === 'anonymous' ? undefined : 'msg-' + i))
    const expected = past.flatMap((_, index) => index === 1 ? (session === 'remove' ? [] : ['second']) : [prompt])
    assert.deepEqual(texts(await step(session, past)), expected)
  }
  // 压缩后同文的新消息不能误用旧位置的规则。
  assert.deepEqual(texts(await step(session, past.slice(1).map((item) => user(prompt, item.id && 'new-' + item.id)))), [prompt, prompt])
}
assert.equal((await submit('edit', 'edit')).hookSpecificOutput.additionalContext, 'extra')
assert.deepEqual(await step('edit', [user('edit', 'original')]), [user('edited', 'original')])
await submit('mutate', 'mutate')
const withAttachment = user('mutate', 'attachment')
withAttachment.content.push({ type: 'input_image', image_url: 'synthetic' })
assert.deepEqual(await step('mutate', [withAttachment]), [{ ...withAttachment, content: [user('mutated').content[0], withAttachment.content[1]] }])
await submit('async', 'late')
await stats()
assert.equal((await submit('async', 'next')).hookSpecificOutput.additionalContext, 'delayed')
assert.equal(await submit('async', 'after'), null)
await submit('async-step', 'late')
await stats()
assert.deepEqual(texts(await step('async-step', [])), ['delayed'])
assert.deepEqual(await step('async-step', []), [])
for (const tool_name of ['substitute', 'pass']) {
  const pre = await hook('tools', 'PreToolUse', { tool_name, tool_use_id: tool_name })
  assert.equal(pre.hookSpecificOutput.additionalContext, 'pre\n\nduring\n\ninjected')
}
assert.equal((await step('tools', [tool('substitute', 'denied')]))[0].output, 'replacement')

const post = (session, value) => hook(session, 'PostToolUse', { tool_name: 'test', tool_use_id: 'same', tool_response: value })
await post('one', 'rewrite')
await post('two', 'normal')
const original = [user('first', 'first'), tool('same', 'rewrite')]
const accepted = [user('first', 'first'), tool('same', 'normal')]
assert.equal((await step('one', original))[1].output, 'changed')
assert.equal((await step('two', accepted))[1].output, 'normal')
await step('two', accepted)
const repeated = [...original, user('second', 'second'), tool('same', 'normal')]
assert.deepEqual((await step('one', repeated)).filter((item) => item.output).map((item) => item.output), ['changed', 'normal'])
assert.deepEqual((await stats()).posts, [['old', 'legacy'], ['one', 'same'], ['two', 'same'], ['one', 'same']])
assert.equal((await step(undefined, original))[1].output, 'changed')
assert.equal((await step(undefined, accepted))[1].output, 'normal')
const parallel = await Promise.all([step('parallel', original), step('parallel', original)])
assert.deepEqual(parallel.map((input) => input[1].output), ['changed', 'changed'])
assert.equal((await stats()).posts.filter(([session]) => session === 'parallel').length, 1)
await submit('tools', 'next')
assert.equal((await step('tools', [tool('substitute', 'denied'), user('next')]))[0].output, 'replacement')

// 多轮钩子后才首次经代理，完整历史仍应将两条同名调用及同文消息归回各自轮次。
await submit('delayed', 'repeat')
await submit('delayed', 'repeat')
await post('delayed', 'rewrite')
await submit('delayed', 'repeat')
await post('delayed', 'normal')
const history = [user('repeat', 'first'), user('repeat'), tool('same', 'rewrite'), user('repeat', 'last'), tool('same', 'normal')]
const replay = async () => (await step('delayed', history)).map((item) => item.output ?? item.content[0].text)
assert.deepEqual(await replay(), ['repeat', 'second', 'changed', 'repeat', 'normal'])
assert.equal((await stats()).posts.filter(([session]) => session === 'delayed').length, 2)

// 强制真实常驻进程重启，重读镜像和改写缓存。
plugins[0].report.inspectedAt++
save()
assert.deepEqual(await replay(), ['repeat', 'second', 'changed', 'repeat', 'normal'])
assert.deepEqual(texts(await step('ids', [1, 2, 3].map((n) => user('repeat', 'msg-' + n)))), ['repeat', 'second', 'repeat'])
assert.deepEqual(texts(await step('anonymous', [1, 2, 3].map(() => user('repeat')))), ['repeat', 'second', 'repeat'])
assert.equal((await step('one', original))[1].output, 'changed')
assert.equal((await step('two', accepted))[1].output, 'normal')
assert.deepEqual((await stats()).posts, [])

function events(parts) {
  const result = []
  const item = { type: 'message', id: 'message', content: [] }
  for (const [content_index, deltas] of parts.entries()) {
    const meta = { output_index: 0, content_index, item_id: item.id }
    const part = { type: 'output_text', text: deltas.join('') }
    item.content.push(part)
    for (const delta of deltas) result.push({ type: 'response.output_text.delta', ...meta, delta })
    result.push({ type: 'response.output_text.done', ...meta, text: part.text })
    result.push({ type: 'response.content_part.done', ...meta, part })
  }
  result.push({ type: 'response.output_item.done', output_index: 0, item })
  result.push({ type: 'response.completed', response: { output: [item] } })
  return result
}
const stream = (source) => responseStream(config, { request: { sessionId: 's' } }, source)
const consume = async (source) => {
  const output = []
  for await (const event of stream(source)) output.push(event)
  return output
}
const multi = await consume(events([['a'], ['drop'], ['b']]))
const byType = (name) => multi.filter((event) => event.type === 'response.' + name)
const expectedParts = ['A', '', 'B']
assert.deepEqual(byType('output_text.delta').map((event) => [event.content_index, event.delta]), [[0, 'A'], [2, 'B']])
assert.deepEqual(byType('output_text.done').map((event) => event.text), expectedParts)
assert.deepEqual(byType('content_part.done').map((event) => event.part.text), expectedParts)
assert.deepEqual(byType('output_item.done')[0].item.content.map((part) => part.text), expectedParts)
assert.deepEqual(multi.at(-1).response.output[0].content.map((part) => part.text), expectedParts)
const deferred = events([['delay'], ['keep']])
const secondItem = { type: 'message', id: 'other', content: [{ type: 'output_text', text: 'other' }, { type: 'output_text', text: 'untouched' }] }
deferred.at(-1).response.output.push(secondItem)
deferred.splice(-1, 0,
  { type: 'response.output_text.delta', output_index: 1, content_index: 0, item_id: secondItem.id, delta: 'other' },
  { type: 'response.output_item.done', output_index: 1, item: secondItem })
const buffered = await consume(deferred)
assert.deepEqual(buffered.filter((event) => event.type === 'response.output_text.delta').map((event) =>
  [event.item_id, event.output_index, event.content_index, event.delta]), [
  ['message', 0, 1, 'KEEP'], ['other', 1, 0, 'OTHER'], ['message', 0, 0, 'DELAY'],
])
assert.deepEqual(buffered.at(-1).response.output.map((item) => item.content.map((part) => part.text)), [['DELAY', 'KEEP'], ['OTHER', 'untouched']])
for (const deltas of [['first', 'fail', 'rest'], ['tail']]) {
  const output = await consume(events([deltas]))
  assert.equal(output.at(-1).response.output[0].content[0].text, deltas.join(''))
  if (deltas.includes('fail')) assert.deepEqual(output.slice(0, 3).map((event) => event.delta), ['FIRST', 'fail', 'rest'])
}
for (const type of ['response.incomplete', 'response.failed', 'response.cancelled']) await consume([{ type }])
for await (const event of stream(events([['a']]))) {
  assert.equal(event.delta, 'A')
  break
}
const controller = new AbortController()
const cancelled = responseStream(config, { signal: controller.signal }, events([['a', 'b']]))
assert.equal((await cancelled.next()).value.delta, 'A')
controller.abort()
assert.equal((await cancelled.next()).done, true)
await assert.rejects(consume((async function* () {
  yield events([['a']])[0]
  throw Error('source interrupted')
})()), /source interrupted/)
const final = await stats()
assert.equal(final.active, 0)
assert.equal(final.aborted, 3)
assert.deepEqual(final.ends, [
  ['completed', 6], ['completed', 7], ['failed', 2], ['failed', 3], ['incomplete', 1], ['failed', 1], ['cancelled', 1],
  ['abandoned', 2], ['cancelled', 2], ['failed', 2],
])
