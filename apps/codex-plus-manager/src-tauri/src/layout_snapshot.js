// 仅取原生控件状态；不读取对话文本、文件名、账号、请求或地址栏。
(() => {
  const visible = node => {
    if (!node || node.closest('[inert], [aria-hidden="true"], [data-app-shell-active-page="false"]')) return false;
    if (node.checkVisibility?.({ visibilityProperty: true, opacityProperty: true }) === false) return false;
    const r = node.getBoundingClientRect();
    return r.width > 0 && r.height > 0 && r.right > 0 && r.bottom > 0 && r.left < innerWidth && r.top < innerHeight;
  };
  const anyVisible = selector => Array.from(document.querySelectorAll(selector)).some(visible);
  const shell = anyVisible('nav[data-app-navigation-rail]') ? 'rail'
    : anyVisible('aside.app-shell-left-panel nav:not([data-app-navigation-rail])') ? 'classic' : 'unknown';
  // 空的 portal 通常 display:none，不能据此判断宿主没有提供插槽。
  const portals = Array.from(document.querySelectorAll('[data-above-composer-portal]'))
    .filter(node => !node.closest('[inert], [aria-hidden="true"], [data-app-shell-active-page="false"], [data-codex-inactive-chat-pane], [data-codex-plus-ext]'));
  const candidates = new Set(portals.flatMap(root => Array.from(root.querySelectorAll(
    '[data-in-progress-fixed-content] button.text-size-chat:has(> span.truncate-text)'
  ))));
  let changeIndicator = portals.length ? 'notDetected' : 'noPortal';
  if (candidates.size) changeIndicator = 'hidden';
  for (const button of candidates) {
    if (!visible(button)) continue;
    const r = button.getBoundingClientRect();
    const hit = document.elementFromPoint((Math.max(0, r.left) + Math.min(innerWidth, r.right)) / 2,
      (Math.max(0, r.top) + Math.min(innerHeight, r.bottom)) / 2);
    if (hit && button.contains(hit)) { changeIndicator = 'visible'; break; }
    changeIndicator = 'obstructed';
  }
  return { shell, changeIndicator, settingsOpen: anyVisible('.codex-plus-page-overlay') };
})()
