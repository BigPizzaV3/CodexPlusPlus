// 仅在用户确认后单次读取桌面主窗口的原生侧栏，不翻页、不访问网络或会话正文。
(() => {
  if (location.protocol !== "app:" || location.host !== "-" || location.pathname !== "/index.html"
      || window.top !== window) return null;
  // 用户切到管理器后 Electron 可能把整个窗口标为 hidden，按行检查是否实际渲染。
  const seen = new Set();
  const items = [];
  for (const row of document.querySelectorAll("[data-sidebar-navigation-root] [data-sidebar-archive-chatgpt-id]")) {
    const id = row.getAttribute("data-sidebar-archive-chatgpt-id");
    if (!id || !/^[a-z0-9][a-z0-9-]{7,127}$/i.test(id) || seen.has(id)
        || row.closest("[data-codex-plus-ext], [data-sidebar-archive-thread-id], [aria-hidden=true], [hidden]")
        || !row.getClientRects().length || row.checkVisibility?.({ visibilityProperty: true, opacityProperty: true }) === false) continue;
    const title = (row.querySelector(".truncate")?.innerText || row.innerText || "")
      .split("\n", 1)[0].trim().replace(/[\p{Cc}\p{Bidi_Control}]/gu, "");
    seen.add(id);
    items.push({ id, title: Array.from(title).slice(0, 256).join("") });
    if (items.length === 500) break;
  }
  return items;
})()
