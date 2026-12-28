  // 嵌入配套 renderer，作用域限于当前插件。只把插件 API 相对路径交给后台。
  const modules = []
  const loader = { load: (module) => modules.push(module) }
  const routed = async (input, init = {}) => {
    const url = typeof input === 'string' ? input : String(input?.url ?? input)
    const path = url.startsWith('api/') ? '/' + url : url
    if (!path.startsWith('/api/')) return globalThis.fetch(input, init)
    const reply = await ctx.backend.call('fetch', {
      path, method: init.method || 'GET', headers: init.headers ?? {}, body: init.body ?? null,
    }, { timeout: 120000 })
    const status = reply?.status ?? 502
    const body = [204, 205, 304].includes(status) ? null : (reply?.body ?? '')
    return new Response(body, { status, headers: reply?.headers ?? {} })
  }
  // Window 的原生方法会校验接收者；不要绑定构造函数或改变静态属性。
  const windowMethods = new Set([
    'addEventListener', 'removeEventListener', 'dispatchEvent', 'getComputedStyle', 'matchMedia',
    'requestAnimationFrame', 'cancelAnimationFrame', 'requestIdleCallback', 'cancelIdleCallback',
    'setTimeout', 'clearTimeout', 'setInterval', 'clearInterval', 'queueMicrotask',
    'scroll', 'scrollTo', 'scrollBy', 'getSelection',
  ])
  const bindings = new Map()
  const window = new Proxy(globalThis.window, {
    get(target, key) {
      if (key === '__ModuleLoader__') return loader
      if (key === 'fetch') return routed
      const value = Reflect.get(target, key, target)
      if (!windowMethods.has(key) || typeof value !== 'function') return value
      const cached = bindings.get(key)
      if (cached?.original === value) return cached.bound
      const bound = value.bind(target)
      bindings.set(key, { original: value, bound })
      return bound
    },
  })
  const fetch = routed
