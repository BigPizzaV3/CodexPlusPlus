// 执行生成器实际写出的页面脚本。用小型插件入口观察它拿到的 Window 与 fetch，
// 不需要浏览器、真实用户配置或网络。
import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { runInNewContext } from 'node:vm'

const host = new EventTarget()
host.Response = Response
host.getComputedStyle = function () { assert.equal(this, host); return 'initial' }
const calls = []
const external = []
let client
const ctx = {
  registerCommand() {},
  backend: { async call(method, request) {
    assert.equal(method, 'fetch')
    calls.push(request)
    if (request.path === '/api/empty') return { status: 204, body: '' }
    return { status: 200, body: 'routed' }
  } },
}
const codexPlus = {
  extension(install) { install(ctx) },
  async dshClient(_, modules) { client = modules.find(entry => entry.id === 'probe') },
}
const source = readFileSync(process.argv[2], 'utf8')
const entry = 'window.__ModuleLoader__.load({'
assert.ok(source.includes(entry))
runInNewContext(source.replace(entry, `window.__ModuleLoader__.load({ id: 'probe', window, fetch });\n${entry}`), {
  window: host, codexPlus, Response, fetch(input) { external.push(input); return new Response('external') },
})
assert.ok(client)
assert.equal(await (await client.fetch('api/demo?x=1', { method: 'POST', body: 'hello' })).text(), 'routed')
await client.window.fetch('/api/demo')
assert.deepEqual(calls.map(c => [c.path, c.method, c.body]), [['/api/demo?x=1', 'POST', 'hello'], ['/api/demo', 'GET', null]])
const ordinary = ['https://example.org/api/demo', '//example.org/api/demo', 'api-other/demo', '/other']
for (const url of ordinary) await client.fetch(url)
assert.deepEqual(external, ordinary)
assert.equal(calls.length, 2)
assert.equal((await client.window.fetch('api/empty')).status, 204)
assert.equal(client.window.Response, Response)
assert.equal(client.window.getComputedStyle(), 'initial')
host.getComputedStyle = function () { assert.equal(this, host); return 'changed' }
assert.equal(client.window.getComputedStyle(), 'changed')
const add = client.window.addEventListener
assert.equal(add, client.window.addEventListener)
let count = 0
const callback = () => count++
add('scroll', callback)
host.dispatchEvent(new Event('scroll'))
client.window.removeEventListener('scroll', callback)
host.dispatchEvent(new Event('scroll'))
assert.equal(count, 1)
