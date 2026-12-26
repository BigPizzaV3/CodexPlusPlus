/**
 * 拓展的管理器面板（codexpp.json 的 `manager.page`）：拓展自己的 HTML 放进沙箱 iframe（允许脚本和表单，
 * 没有同源、弹窗、顶层跳转），页面里拿不到 Tauri 接口，资源请求与表单外发受独立文档的 CSP 限制；经 postMessage 调
 * 宿主开放的几样：本拓展的配置、本拓展的常驻后台、本拓展 assets/ 里的资源、提示条、主题，
 * 以及清单 `manager.data` 声明过的只读管理器数据（`data`）、跳到管理器别的页面（`navigate`），
 * 和清单 `permissions.routes` 声明过、开放给拓展页面的 Codex++ 数据路由（`call`，例如桌宠的图库与音效）。
 *
 * 消息格式：页面 → 宿主 `{ __codexPlusManager: 1, id, method, params }`，宿主 → 页面
 * `{ __codexPlusManager: 1, id, ok, value | error }`；宿主主动推的事件 `{ __codexPlusManager: 1, event, value }`。
 */

export type ManagerTheme = "dark" | "light";

export type ManagerBridgeDeps = {
  config(): Record<string, unknown>;
  saveConfig(values: Record<string, unknown>): Promise<boolean>;
  backendCall(method: string, params: unknown): Promise<unknown>;
  asset(path: string): Promise<string>;
  toast(message: string): void;
  resize(height: number): void;
  theme(): ManagerTheme;
  /** 清单 manager.data 声明过的只读数据；没给时 data 方法不可用。 */
  data?(name: string, params: Record<string, unknown>): Promise<unknown>;
  /** 跳到管理器的另一个页面（路由 id，或 ext:<拓展 key> 打开另一个拓展页面）。 */
  navigate?(target: string): boolean;
  /** 调本拓展清单声明过的数据路由；没给时 call 方法不可用。 */
  call?(route: string, payload: Record<string, unknown>): Promise<unknown>;
};

export type ManagerRequest = { __codexPlusManager: 1; id: number; method: string; params?: unknown; token?: string };
export type ManagerReply = { __codexPlusManager: 1; id: number; ok: boolean; value?: unknown; error?: string };

export const MANAGER_PANEL_MIN_HEIGHT = 80;
export const MANAGER_PANEL_MAX_HEIGHT = 2000;

export function isManagerRequest(data: unknown, expectedToken?: string): data is ManagerRequest {
  const message = data as Partial<ManagerRequest> | null;
  if (!message || message.__codexPlusManager !== 1 || typeof message.id !== "number" || typeof message.method !== "string") {
    return false;
  }
  if (expectedToken !== undefined) {
    return typeof message.token === "string" && message.token.length > 0 && message.token === expectedToken;
  }
  return true;
}

const record = (value: unknown): Record<string, unknown> =>
  value && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : {};

/** 处理一条页面请求，返回给页面的回复。未知方法、参数不对都回 ok: false，不抛错。 */
export async function handleManagerRequest(request: ManagerRequest, deps: ManagerBridgeDeps): Promise<ManagerReply> {
  const reply = (value: unknown): ManagerReply => ({ __codexPlusManager: 1, id: request.id, ok: true, value });
  const fail = (error: unknown): ManagerReply => ({
    __codexPlusManager: 1, id: request.id, ok: false, error: error instanceof Error ? error.message : String(error),
  });
  const params = record(request.params);
  try {
    switch (request.method) {
      case "config.get":
        return reply(deps.config());
      case "config.set": {
        const values = record(params.values);
        if (!(await deps.saveConfig(values))) return fail("配置没有保存（类型不符或拓展未声明该配置项）");
        return reply(deps.config());
      }
      case "backend.call": {
        const method = typeof params.method === "string" ? params.method.trim() : "";
        if (!method) return fail("backend.call 需要方法名");
        return reply(await deps.backendCall(method, params.params ?? null));
      }
      case "asset": {
        const path = typeof params.path === "string" ? params.path : "";
        if (!path) return fail("asset 需要包内路径");
        return reply(await deps.asset(path));
      }
      case "toast":
        deps.toast(String(params.message ?? "").slice(0, 300));
        return reply(null);
      case "resize": {
        const height = Number(params.height);
        if (!Number.isFinite(height)) return fail("resize 需要高度");
        deps.resize(Math.min(MANAGER_PANEL_MAX_HEIGHT, Math.max(MANAGER_PANEL_MIN_HEIGHT, Math.ceil(height))));
        return reply(null);
      }
      case "theme":
        return reply(deps.theme());
      case "data": {
        const name = typeof params.name === "string" ? params.name : "";
        if (!name) return fail("data 需要数据名");
        if (!deps.data) return fail("这个面板不能读管理器数据");
        return reply(await deps.data(name, record(params.params)));
      }
      case "call": {
        const route = typeof params.route === "string" ? params.route.trim() : "";
        if (!route) return fail("call 需要路由");
        if (!deps.call) return fail("这个面板不能调用路由");
        return reply(await deps.call(route, record(params.payload)));
      }
      case "navigate": {
        const target = typeof params.target === "string" ? params.target.trim() : "";
        if (!target || !deps.navigate) return fail("navigate 需要页面名");
        if (!deps.navigate(target)) return fail(`没有这个页面：${target}`);
        return reply(null);
      }
      default:
        return fail(`不支持的方法：${request.method}`);
    }
  } catch (error) {
    return fail(error);
  }
}

/** 文档 ID 和消息令牌各用独立的 128 位随机值，兼容没有 randomUUID 的 WebView。 */
export function managerPanelId(): string {
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  return Array.from(bytes, byte => byte.toString(16).padStart(2, "0")).join("");
}

/** 将每份文档的桥接令牌封进闭包，并在运行拓展 HTML 前移除包含令牌的脚本节点。 */
export function managerPanelBootstrap(bridgeToken?: string): string {
  const tokenDecl = bridgeToken ? `  const bridgeToken = ${JSON.stringify(bridgeToken)};\n` : "";
  const postPayload = bridgeToken
    ? "{ __codexPlusManager: 1, token: bridgeToken, id, method, params }"
    : "{ __codexPlusManager: 1, id, method, params }";
  return `(() => {
  document.currentScript?.remove();
${tokenDecl}  let seq = 0;
  const pending = new Map();
  const listeners = { theme: new Set(), config: new Set() };
  const request = (method, params) => new Promise((resolve, reject) => {
    const id = ++seq;
    pending.set(id, { resolve, reject });
    parent.postMessage(${postPayload}, "*");
  });
  addEventListener("message", (event) => {
    const data = event.data;
    if (event.source !== parent || !data || data.__codexPlusManager !== 1) return;
    if (data.event) {
      if (data.event === "theme") document.documentElement.dataset.theme = data.value;
      (listeners[data.event] || new Set()).forEach((handler) => { try { handler(data.value); } catch (error) { console.error(error); } });
      return;
    }
    const entry = pending.get(data.id);
    if (!entry) return;
    pending.delete(data.id);
    if (data.ok) entry.resolve(data.value); else entry.reject(new Error(data.error || "调用失败"));
  });
  const on = (name) => (handler) => { listeners[name].add(handler); return () => listeners[name].delete(handler); };
  window.codexPlusManager = Object.freeze({
    config: Object.freeze({ get: () => request("config.get"), set: (values) => request("config.set", { values }), onChange: on("config") }),
    backend: Object.freeze({ call: (method, params) => request("backend.call", { method, params }) }),
    asset: (path) => request("asset", { path }),
    toast: (message) => request("toast", { message }),
    theme: () => request("theme"),
    onTheme: on("theme"),
    data: (name, params) => request("data", { name, params }),
    navigate: (target) => request("navigate", { target }),
    call: (route, payload) => request("call", { route, payload }),
  });
  const report = () => request("resize", { height: document.documentElement.scrollHeight }).catch(() => {});
  addEventListener("load", report);
  if (typeof ResizeObserver === "function") {
    const observer = new ResizeObserver(report);
    const watch = () => document.body ? observer.observe(document.body) : setTimeout(watch, 0);
    watch();
  }
})();`;
}

/** 注入到面板页最前面的引导脚本（无令牌基础版，供单元测试与兼容导出）。 */
export const MANAGER_PANEL_BOOTSTRAP = managerPanelBootstrap();
