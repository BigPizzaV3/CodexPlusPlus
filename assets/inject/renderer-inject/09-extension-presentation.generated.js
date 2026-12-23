  // Generated from extension-cards.css, extension-markdown.js and extension-publish.js by assemble-renderer-inject.mjs.
  const codexPlusExtensionCardsCss = "/* 两个宿主共用布局；颜色随各自的明暗主题。 */\n:root .shell .ext-market-grid {\n  --ext-fg: hsl(var(--foreground));\n  --ext-sub: hsl(var(--muted-foreground));\n  --ext-bg: hsl(var(--card));\n  --ext-line: hsl(var(--border));\n  --ext-accent: hsl(var(--primary));\n  --ext-ok: hsl(var(--status-success));\n  --ext-warn: hsl(var(--status-warning));\n  --ext-danger: hsl(var(--status-error));\n}\n.codex-plus-extensions-grid {\n  --ext-fg: var(--codex-plus-text);\n  --ext-sub: var(--codex-plus-text-secondary);\n  --ext-bg: var(--codex-plus-settings-card-bg, var(--codex-plus-bg-secondary));\n  --ext-line: var(--codex-plus-settings-card-border, var(--codex-plus-border));\n  --ext-accent: var(--codex-plus-switch-on);\n  --ext-ok: var(--codex-plus-success);\n  --ext-warn: var(--codex-plus-warning);\n  --ext-danger: var(--codex-plus-danger);\n}\n:is(:root .shell .ext-market-grid, .codex-plus-extensions-grid) {\n  display: grid;\n  grid-template-columns: repeat(auto-fill, minmax(min(224px, 100%), 1fr));\n  gap: 10px 12px;\n  min-width: 0;\n  align-items: stretch;\n}\n:is(:root .shell .ext-cover-card, .codex-plus-extension-card:not(.codex-plus-dsh-plugin)) {\n  display: flex;\n  flex-direction: column;\n  min-width: 0;\n  padding: 0;\n  border: 1px solid var(--ext-line);\n  border-radius: 8px;\n  color: var(--ext-fg);\n  background: var(--ext-bg);\n  font: 400 13px/18px \"Segoe UI\", system-ui, \"PingFang SC\", \"Microsoft YaHei UI\", sans-serif;\n  letter-spacing: 0;\n  transition: border-color .15s ease, box-shadow .15s ease;\n\n  &:hover, &:focus-within {\n    border-color: color-mix(in srgb, var(--ext-fg) 20%, var(--ext-line));\n    box-shadow: 0 2px 8px rgb(0 0 0 / 7%);\n  }\n  & :is(.ext-market-row-main, .codex-plus-extension-card-select) {\n    display: flex;\n    flex: 1;\n    flex-direction: column;\n    align-items: stretch;\n    gap: 0;\n    min-width: 0;\n    padding: 0;\n    text-align: start;\n    text-decoration: none;\n    border-radius: 7px 7px 0 0;\n    border: 0;\n    background: none;\n    font: inherit;\n    letter-spacing: 0;\n    color: inherit;\n  }\n  & :is(button, a):not(:disabled) { cursor: pointer; }\n  & :is(button, a):focus-visible { outline: 2px solid var(--ext-accent); outline-offset: -2px; }\n  &[data-muted=\"true\"] .ext-market-row-main,\n  &[data-dimmed=\"true\"] .codex-plus-extension-card-select { opacity: .68; }\n\n  & :is(.ext-cover-stage, .codex-plus-extension-cover) {\n    position: relative;\n    display: block;\n    flex: none;\n    overflow: hidden;\n    border-radius: 7px 7px 0 0;\n    width: 100%;\n    aspect-ratio: 5 / 2;\n    min-height: 78px;\n    max-height: 90px;\n    background: color-mix(in srgb, var(--ext-fg) 5%, var(--ext-bg));\n  }\n  & :is(.ext-cover-img, .codex-plus-extension-cover-img) {\n    position: absolute;\n    inset: 0;\n    width: 100%;\n    height: 100%;\n    object-fit: cover;\n  }\n  & .codex-plus-extension-cover[data-has-image=\"true\"] .codex-plus-extension-cover-auto { display: none; }\n  & :is(.ext-cover-float-badge, .codex-plus-extension-cover-float) {\n    position: absolute;\n    top: 8px;\n    right: 12px;\n  }\n  & :is(.ext-cover-auto, .codex-plus-extension-cover-auto) {\n    --ink: #6f64cb;\n    &[data-palette=\"1\"] { --ink: #008879; }\n    &[data-palette=\"2\"] { --ink: #b87916; }\n    &[data-palette=\"3\"] { --ink: #d4516f; }\n    &[data-palette=\"4\"] { --ink: #227dcc; }\n    &[data-palette=\"5\"] { --ink: #a0569e; }\n    &[data-palette=\"6\"] { --ink: #519049; }\n    &[data-palette=\"7\"] { --ink: #c3592f; }\n    position: absolute;\n    inset: 0;\n    display: flex;\n    flex-direction: column;\n    justify-content: space-between;\n    gap: 3px;\n    padding: 8px 12px;\n    color: color-mix(in srgb, var(--ink) 33%, var(--ext-fg));\n    background: linear-gradient(120deg, color-mix(in srgb, var(--ink) 12%, var(--ext-bg)), color-mix(in srgb, var(--ink) 27%, var(--ext-bg)));\n  }\n  & :is(.ext-cover-watermark, .codex-plus-extension-cover-watermark) {\n    position: absolute;\n    bottom: -16px;\n    right: -4px;\n    color: var(--ink);\n    opacity: .16;\n    font: 800 86px/1 \"Segoe UI\", system-ui, sans-serif;\n  }\n  & :is(.ext-cover-auto-top, .codex-plus-extension-cover-top) {\n    display: flex;\n    align-items: center;\n    justify-content: space-between;\n    gap: 6px;\n  }\n  & :is(.ext-cover-auto-bottom, .codex-plus-extension-cover-bottom) { position: relative; }\n  & :is(.ext-cover-eyebrow, .codex-plus-extension-cover-eyebrow, .ext-cover-slug, .codex-plus-extension-cover-slug, .ext-cover-chip, .codex-plus-extension-cover-chip) {\n    display: block;\n    overflow: hidden;\n    text-overflow: ellipsis;\n    white-space: nowrap;\n    font-size: 11.5px;\n    line-height: 16px;\n  }\n  & :is(.ext-cover-slug, .codex-plus-extension-cover-slug) { font-size: 15px; line-height: 20px; font-weight: 650; }\n  & :is(.ext-cover-chips, .codex-plus-extension-cover-chips) { display: flex; gap: 8px; margin-top: 1px; }\n  & :is(.ext-cover-auto-badge .cx-badge, .ext-cover-float-badge .cx-badge, .codex-plus-extension-cover-pill) {\n    display: inline-flex;\n    align-items: center;\n    gap: 3px;\n    padding: 0 7px;\n    height: 20px;\n    border: 0;\n    border-radius: 5px;\n    color: var(--ext-fg);\n    background: color-mix(in srgb, var(--ext-bg) 94%, transparent);\n    font-size: 11px;\n    font-weight: 550;\n    white-space: nowrap;\n    box-shadow: 0 1px 3px rgb(0 0 0 / 8%);\n  }\n  & :is(.ext-cover-body, .codex-plus-extension-card-body) {\n    display: grid;\n    grid-template-rows: 38px 36px;\n    gap: 4px;\n    padding: 8px 12px;\n    min-width: 0;\n  }\n  & :is(.ext-cover-head, .codex-plus-extension-card-head) {\n    display: flex;\n    align-items: center;\n    gap: 8px;\n    min-width: 0;\n  }\n  & :is(.ext-local-icon-shell, .ext-market-icon, .codex-plus-extension-card-icon) {\n    position: relative;\n    flex: none;\n    display: inline-grid;\n    place-items: center;\n    width: 32px;\n    height: 32px;\n    box-sizing: border-box;\n  }\n  & .ext-local-status-dot {\n    position: absolute;\n    right: -2px;\n    bottom: -2px;\n    box-sizing: border-box;\n    width: 10px;\n    height: 10px;\n    border-radius: 50%;\n    border: 2px solid var(--ext-bg);\n    background: color-mix(in srgb, var(--ext-sub) 55%, transparent);\n    &[data-tone=\"ok\"] { background: var(--ext-ok); }\n    &[data-tone=\"warn\"] { background: var(--ext-warn); }\n    &[data-tone=\"danger\"] { background: var(--ext-danger); }\n  }\n  & :is(.ext-market-icon, .codex-plus-extension-card-icon) {\n    overflow: hidden;\n    border: 1px solid var(--ext-line);\n    border-radius: 8px;\n    background: color-mix(in srgb, var(--ext-fg) 5%, var(--ext-bg));\n    color: var(--ext-sub);\n    font-size: 13px;\n    font-weight: 600;\n  }\n  & :is(.ext-market-icon img.ext-row-avatar, .codex-plus-extension-card-icon img):not([data-loading=\"true\"]) {\n    display: block;\n    width: 30px;\n    height: 30px;\n    object-fit: cover;\n  }\n  & .codex-plus-extension-card-icon svg { width: 20px; height: 20px; }\n  & :is(.ext-market-row-text, .codex-plus-extension-card-copy) {\n    display: grid;\n    min-width: 0;\n    gap: 1px;\n  }\n  & :is(.ext-market-row-title, .codex-plus-extension-card-heading) { min-width: 0; }\n  & :is(.ext-market-row-title strong, .codex-plus-extension-card-title) {\n    display: block;\n    color: var(--ext-fg);\n    overflow: hidden;\n    white-space: nowrap;\n    text-overflow: ellipsis;\n    font-size: 14px;\n    line-height: 19px;\n    font-weight: 600;\n    letter-spacing: 0;\n  }\n  & :is(.ext-market-row-badges, .codex-plus-extension-card-badges) {\n    display: flex;\n    flex-wrap: wrap;\n    align-items: center;\n    gap: 4px;\n    overflow: hidden;\n    max-height: 18px;\n    font-size: 11px;\n    line-height: 17px;\n    color: var(--ext-sub);\n  }\n  & :is(.ext-market-row-description, .codex-plus-extension-card-description) {\n    display: -webkit-box;\n    -webkit-box-orient: vertical;\n    -webkit-line-clamp: 2;\n    overflow: hidden;\n    overflow-wrap: anywhere;\n    font: inherit;\n    color: var(--ext-sub);\n  }\n  & :is(.ext-market-row-controls, .codex-plus-extension-card-actions) {\n    display: flex;\n    align-items: center;\n    justify-content: space-between;\n    gap: 4px;\n    height: 40px;\n    box-sizing: border-box;\n    padding: 0 6px 0 12px;\n    border-top: 1px solid color-mix(in srgb, var(--ext-line) 75%, transparent);\n    color: var(--ext-sub);\n  }\n  & :is(.ext-cover-meta, .codex-plus-extension-card-meta) {\n    font-size: 12px;\n    font-variant-numeric: tabular-nums;\n    &:has(span) { display: flex; gap: 4px; }\n    &, & > span { min-width: 0; overflow: hidden; white-space: nowrap; text-overflow: ellipsis; }\n    & > span + span { flex: none; max-width: 64%; }\n  }\n  & :is(.ext-cover-actions, .codex-plus-extension-card-buttons, .ext-market-row-more) {\n    display: inline-flex;\n    align-items: center;\n    gap: 4px;\n    flex: none;\n  }\n  & .toggle-switch-visual { width: 32px; height: 20px; }\n  & .toggle-switch-thumb { top: 2px; left: 2px; }\n  & .relay-bare-switch > input:checked ~ .toggle-switch-visual .toggle-switch-thumb { transform: translateX(12px); }\n  & .codex-plus-toggle[data-enabled=\"true\"] { background: var(--ext-ok); }\n  & :is(.mg-icon-button, .cx-icon-button, .codex-plus-discovery-icon-button, .ext-install-pill) {\n    display: inline-flex;\n    align-items: center;\n    justify-content: center;\n    flex: none;\n    width: 30px;\n    height: 30px;\n    padding: 0;\n    border: none;\n    border-radius: 6px;\n    background: none;\n    color: var(--ext-sub);\n    & svg { width: 16px; height: 16px; }\n    &:is(.ext-install-pill, .codex-plus-install-pill) {\n      width: auto;\n      padding: 0 10px;\n      gap: 4px;\n      color: var(--ext-fg);\n      border-radius: 14px;\n      border: 1px solid var(--ext-line);\n      font: 550 12px/18px \"Segoe UI\", system-ui, sans-serif;\n      & svg { width: 14px; height: 14px; }\n    }\n    &:is(button):hover:not(:disabled), &[aria-expanded=\"true\"] {\n      color: var(--ext-fg);\n      background: color-mix(in srgb, var(--ext-fg) 8%, transparent);\n    }\n  }\n}\n\n/* README 的 Markdown 正文。 */\n.codex-plus-markdown { color: var(--codex-plus-text); font-size: 14px; line-height: 1.65; overflow-wrap: anywhere; }\n.codex-plus-markdown > :first-child { margin-top: 0; }\n.codex-plus-markdown h1, .codex-plus-markdown h2, .codex-plus-markdown h3, .codex-plus-markdown h4, .codex-plus-markdown h5, .codex-plus-markdown h6 { margin: 1.4em 0 .6em; font-weight: 600; line-height: 1.3; }\n.codex-plus-markdown h1 { font-size: 24px; padding-bottom: .3em; border-bottom: 1px solid var(--codex-plus-border-subtle); }\n.codex-plus-markdown h2 { font-size: 19px; padding-bottom: .3em; border-bottom: 1px solid var(--codex-plus-border-subtle); }\n.codex-plus-markdown h3 { font-size: 16px; }\n.codex-plus-markdown h4, .codex-plus-markdown h5, .codex-plus-markdown h6 { font-size: 14px; }\n.codex-plus-markdown p, .codex-plus-markdown ul, .codex-plus-markdown ol, .codex-plus-markdown blockquote, .codex-plus-markdown pre, .codex-plus-markdown .codex-plus-markdown-table { margin: 0 0 12px; }\n/* Codex 自己的样式把列表符号清掉了，这里补回。 */\n.codex-plus-markdown ul, .codex-plus-markdown ol { padding-left: 22px; }\n.codex-plus-markdown ul { list-style: disc; }\n.codex-plus-markdown ul ul { list-style: circle; }\n.codex-plus-markdown ol { list-style: decimal; }\n.codex-plus-markdown li { display: list-item; }\n.codex-plus-markdown li + li { margin-top: 2px; }\n.codex-plus-markdown li > ul, .codex-plus-markdown li > ol { margin: 2px 0 0; }\n.codex-plus-markdown li.codex-plus-markdown-task { list-style: none; margin-left: -20px; }\n.codex-plus-markdown li.codex-plus-markdown-task input { margin: 0 6px 0 0; vertical-align: -1px; }\n.codex-plus-markdown a { color: var(--color-text-link, var(--color-token-text-link, var(--codex-plus-switch-on, #3485ff))); text-decoration: none; }\n.codex-plus-markdown a:hover { text-decoration: underline; }\n.codex-plus-markdown code { padding: 1px 5px; border-radius: 4px; background: var(--codex-plus-bg-hover); font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: .88em; }\n.codex-plus-markdown pre { overflow: auto; padding: 12px 14px; border-radius: 8px; background: var(--codex-plus-bg-hover); line-height: 1.5; }\n.codex-plus-markdown pre code { padding: 0; background: transparent; font-size: 12px; white-space: pre; }\n.codex-plus-markdown blockquote { padding: 0 0 0 12px; border-left: 3px solid var(--codex-plus-border); color: var(--codex-plus-text-secondary); }\n.codex-plus-markdown hr { height: 1px; margin: 20px 0; border: 0; background: var(--codex-plus-border-subtle); }\n.codex-plus-markdown img { max-width: 100%; vertical-align: middle; }\n.codex-plus-markdown .codex-plus-markdown-table { overflow-x: auto; }\n.codex-plus-markdown table { border-collapse: collapse; font-size: 13px; }\n.codex-plus-markdown th, .codex-plus-markdown td { padding: 6px 12px; border: 1px solid var(--codex-plus-border-subtle); }\n.codex-plus-markdown th { background: var(--codex-plus-bg-hover); font-weight: 600; }\n";
/**
 * 拓展 README 的 Markdown 渲染。原样先转义，原始 HTML 一律当文字显示（HTML 注释直接去掉）；
 * 链接只放行 http(s)、mailto 和页内锚点，图片只放行 https、常见图片 data URL 和包内 `assets/` 资源
 * （`options.assets`：后台随 README 给的 路径 → data URL）。覆盖 README 常用语法：标题（含 Setext）、段落、
 * 无序/有序/任务列表（可嵌套）、引用、围栏/缩进代码块、表格、分隔线，行内代码、粗体、斜体、删除线、链接、图片、自动链接、换行。
 */
function renderCodexPlusMarkdown(source, options = {}) {
  const escapeHtml = (value) => String(value).replaceAll("&", "&amp;").replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;").replaceAll('"', "&quot;").replaceAll("'", "&#39;");
  const assets = options.assets && typeof options.assets === "object" ? options.assets : {};
  const text = String(source || "").replace(/\0/g, "").replace(/\r\n?/g, "\n").replace(/<!--[\s\S]*?-->/g, "").replace(/\t/g, "    ");
  const slugs = new Map();
  const slug = (value) => {
    const base = String(value).toLowerCase().replace(/<[^>]*>/g, "").replace(/&[a-z#0-9]+;/g, "").trim()
      .replace(/[^\p{L}\p{N}\s-]/gu, "").replace(/\s+/g, "-") || "section";
    const count = slugs.get(base) || 0;
    slugs.set(base, count + 1);
    return count ? `${base}-${count}` : base;
  };
  const safeHref = (url) => {
    const value = String(url || "").trim();
    if (value.includes("\0")) return null;
    if (/^(https?:|mailto:)/i.test(value)) return { href: value, external: true };
    if (/^#[^\s]*$/.test(value)) return { anchor: value.slice(1) };
    return null;
  };
  const safeSrc = (url) => {
    const value = String(url || "").trim();
    if (value.includes("\0")) return "";
    if (/^https:\/\//i.test(value) || /^data:image\/(png|jpe?g|gif|webp);base64,[a-z0-9+/=]+$/i.test(value)) return value;
    const relative = value.replace(/^\.?\//, "");
    if (Object.hasOwn(assets, relative) && typeof assets[relative] === "string") return assets[relative];
    if (options.baseUrl && !/^(?:[a-z][\w+.-]*:|[/\\])/i.test(value) && !/^(?:[a-z][\w+.-]*:|[/\\])/i.test(relative)) {
      try {
        const resolved = new URL(relative, options.baseUrl);
        if (resolved.href.startsWith(options.baseUrl)) return resolved.href;
      } catch {
        return "";
      }
    }
    return "";
  };

  const inline = (raw, stash = []) => {
    const keep = (html) => `\u0000${stash.push(html) - 1}\u0000`;
    // 行内标记只能在文本里还原，不允许把暂存的 HTML 插入属性。
    const attr = (value) => escapeHtml(value.replace(/\0\d+\0/g, ""));
    let value = String(raw);
    value = value.replace(/(`+)([\s\S]*?[^`])\1(?!`)/g, (_, _ticks, code) => keep(`<code>${escapeHtml(code.trim())}</code>`));
    value = value.replace(/\\([\\`*_{}\[\]()#+\-.!|~<>])/g, (_, char) => keep(escapeHtml(char)));
    value = value.replace(/!\[([^\]]*)\]\(\s*<?((?:[^()\s<>]|\([^()\s]*\))+)>?(?:\s+"([^"]*)")?\s*\)/g, (_, alt, url, title) => {
      const src = safeSrc(url);
      if (!src) return keep(escapeHtml(alt));
      return keep(`<img src="${escapeHtml(src)}" alt="${attr(alt)}"${title ? ` title="${attr(title)}"` : ""} loading="lazy" referrerpolicy="no-referrer" />`);
    });
    value = value.replace(/<(https?:\/\/[^\s>\0]+)>/g, (_, url) => keep(`<a href="${escapeHtml(url)}" target="_blank" rel="noreferrer">${escapeHtml(url)}</a>`));
    value = value.replace(/\[((?:[^\[\]]|\[[^\]]*\])+)\]\(\s*<?((?:[^()\s<>]|\([^()\s]*\))+)>?(?:\s+"([^"]*)")?\s*\)/g, (_, label, url) => {
      const link = safeHref(url);
      const body = inline(label, stash);
      if (!link) return keep(body);
      if (link.anchor !== undefined) return keep(`<a href="#" data-codex-plus-md-anchor="${escapeHtml(link.anchor)}">${body}</a>`);
      return keep(`<a href="${escapeHtml(link.href)}" target="_blank" rel="noreferrer">${body}</a>`);
    });
    value = value.replace(/https?:\/\/[^\s<>()\u0000]+[^\s<>()\u0000.,;:!?'"]/g, (url) => keep(`<a href="${escapeHtml(url)}" target="_blank" rel="noreferrer">${escapeHtml(url)}</a>`));
    value = escapeHtml(value)
      .replace(/(\*\*|__)(?=\S)([\s\S]*?\S)\1/g, "<strong>$2</strong>")
      .replace(/~~(?=\S)([\s\S]*?\S)~~/g, "<del>$1</del>")
      .replace(/\*(?=[^\s*])([\s\S]*?[^\s*])\*/g, "<em>$1</em>")
      .replace(/(^|[^\p{L}\p{N}_])_(?=\S)([\s\S]*?\S)_(?![\p{L}\p{N}_])/gu, "$1<em>$2</em>")
      .replace(/(?: {2,}|\\)\n/g, "<br />")
      .replace(/\n/g, " ");
    return value.replace(/\u0000(\d+)\u0000/g, (_, index) => stash[Number(index)]);
  };

  const fenceRe = /^ {0,3}(`{3,}|~{3,})\s*([^`\s]*)/;
  const headingRe = /^ {0,3}(#{1,6})(?:\s+(.*?))?\s*#*\s*$/;
  const hrRe = /^ {0,3}([-*_])(?:\s*\1){2,}\s*$/;
  const listRe = /^( *)([-*+]|\d{1,9}[.)])(?:\s+(.*)|$)/;
  const quoteRe = /^ {0,3}>/;
  const tableSepRe = /^\s*\|?\s*:?-{1,}:?\s*(\|\s*:?-{1,}:?\s*)*\|?\s*$/;
  const leading = (line) => line.match(/^ */)[0].length;
  const isBlockStart = (line) => fenceRe.test(line) || headingRe.test(line) || hrRe.test(line) || listRe.test(line) || quoteRe.test(line);
  const splitRow = (line) => line.trim().replace(/\\\|/g, "\0").replace(/^\||\|$/g, "")
    .split("|").map((cell) => cell.trim().replaceAll("\0", "|"));

  const blocks = (lines, depth = 0) => {
    if (depth >= 32) return escapeHtml(lines.join("\n"));
    const out = [];
    let i = 0;
    while (i < lines.length) {
      const line = lines[i];
      if (!line.trim()) { i++; continue; }
      const fence = line.match(fenceRe);
      if (fence) {
        const marker = fence[1];
        const body = [];
        i++;
        while (i < lines.length && !new RegExp(`^ {0,3}${marker[0] === "`" ? "`" : "~"}{${marker.length},}\\s*$`).test(lines[i])) body.push(lines[i++]);
        i++;
        const lang = fence[2] ? ` data-lang="${escapeHtml(fence[2])}"` : "";
        out.push(`<pre><code${lang}>${escapeHtml(body.join("\n"))}</code></pre>`);
        continue;
      }
      if (leading(line) >= 4) {
        const body = [];
        while (i < lines.length && (leading(lines[i]) >= 4 || !lines[i].trim())) body.push(lines[i++].slice(4));
        while (body.length && !body[body.length - 1].trim()) body.pop();
        out.push(`<pre><code>${escapeHtml(body.join("\n"))}</code></pre>`);
        continue;
      }
      const heading = line.match(headingRe);
      if (heading) {
        const level = heading[1].length;
        const html = inline(heading[2] || "");
        out.push(`<h${level} id="codex-plus-md-${escapeHtml(slug(html))}">${html}</h${level}>`);
        i++;
        continue;
      }
      if (hrRe.test(line)) { out.push("<hr />"); i++; continue; }
      if (quoteRe.test(line)) {
        const body = [];
        while (i < lines.length && lines[i].trim() && (quoteRe.test(lines[i]) || !isBlockStart(lines[i]))) {
          body.push(lines[i].replace(/^ {0,3}> ?/, ""));
          i++;
        }
        out.push(`<blockquote>${blocks(body, depth + 1)}</blockquote>`);
        continue;
      }
      const list = line.match(listRe);
      if (list) {
        const indent = list[1].length;
        const ordered = /\d/.test(list[2]);
        const start = ordered ? parseInt(list[2], 10) : 1;
        const items = [];
        let loose = false;
        while (i < lines.length) {
          if (!lines[i].trim()) {
            let next = i;
            while (next < lines.length && !lines[next].trim()) next++;
            const sibling = lines[next]?.match(listRe);
            if (!sibling || sibling[1].length !== indent || /\d/.test(sibling[2]) !== ordered) break;
            loose = true;
            i = next;
          }
          const item = lines[i].match(listRe);
          if (!item || item[1].length !== indent || /\d/.test(item[2]) !== ordered) break;
          const contentIndent = item[1].length + item[2].length + 1;
          const body = [item[3] || ""];
          i++;
          while (i < lines.length) {
            const current = lines[i];
            if (!current.trim()) {
              let next = i;
              while (next < lines.length && !lines[next].trim()) next++;
              if (next < lines.length && leading(lines[next]) > indent && !(listRe.test(lines[next]) && leading(lines[next]) === indent)) {
                body.push("");
                loose = true;
                i++;
                continue;
              }
              break;
            }
            if (leading(current) > indent) { body.push(current.slice(Math.min(leading(current), contentIndent))); i++; continue; }
            if (!isBlockStart(current) && !(i + 1 < lines.length && tableSepRe.test(lines[i + 1]) && current.includes("|"))) { body.push(current.trim()); i++; continue; }
            break;
          }
          items.push(body);
        }
        const html = items.map((body) => {
          let first = body[0];
          let check = "";
          const task = first.match(/^\[([ xX])\]\s+/);
          if (task) {
            check = `<input type="checkbox" disabled${task[1] === " " ? "" : " checked"} /> `;
            first = first.slice(task[0].length);
          }
          let content = blocks([first, ...body.slice(1)], depth + 1);
          if (!loose) content = content.replace(/<p>([\s\S]*?)<\/p>/g, "$1");
          return `<li${task ? ' class="codex-plus-markdown-task"' : ""}>${check}${content}</li>`;
        }).join("");
        out.push(ordered ? `<ol${start !== 1 ? ` start="${start}"` : ""}>${html}</ol>` : `<ul>${html}</ul>`);
        continue;
      }
      if (line.includes("|") && i + 1 < lines.length && tableSepRe.test(lines[i + 1]) && lines[i + 1].includes("-")) {
        const head = splitRow(line);
        const aligns = splitRow(lines[i + 1]).map((cell) => (cell.startsWith(":") && cell.endsWith(":") ? "center" : cell.endsWith(":") ? "right" : cell.startsWith(":") ? "left" : ""));
        i += 2;
        const rows = [];
        while (i < lines.length && lines[i].trim() && lines[i].includes("|")) rows.push(splitRow(lines[i++]));
        const cell = (tag, value, index) => `<${tag}${aligns[index] ? ` style="text-align:${aligns[index]}"` : ""}>${inline(value || "")}</${tag}>`;
        out.push(`<div class="codex-plus-markdown-table"><table><thead><tr>${head.map((value, index) => cell("th", value, index)).join("")}</tr></thead><tbody>${rows.map((row) => `<tr>${head.map((_, index) => cell("td", row[index], index)).join("")}</tr>`).join("")}</tbody></table></div>`);
        continue;
      }
      const paragraph = [];
      while (i < lines.length && lines[i].trim()) {
        if (paragraph.length && /^ {0,3}(=+|-+)\s*$/.test(lines[i])) break;
        if (paragraph.length && (isBlockStart(lines[i]) || (lines[i].includes("|") && i + 1 < lines.length && tableSepRe.test(lines[i + 1]) && lines[i + 1].includes("-")))) break;
        paragraph.push(paragraph.length ? lines[i].replace(/^ +/, "") : lines[i].trim());
        i++;
      }
      const setext = i < lines.length ? lines[i].match(/^ {0,3}(=+|-+)\s*$/) : null;
      if (setext && paragraph.length) {
        const level = setext[1][0] === "=" ? 1 : 2;
        const html = inline(paragraph.join("\n"));
        out.push(`<h${level} id="codex-plus-md-${escapeHtml(slug(html))}">${html}</h${level}>`);
        i++;
        continue;
      }
      out.push(`<p>${inline(paragraph.join("\n"))}</p>`);
    }
    return out.join("");
  };
  return blocks(text.split("\n"));
}

// 本机封面使用带文件版本的引用；只缓存最近的图片，失败后允许重试。
const extensionPreviews = new Map();
async function loadExtensionPreview(src, request) {
  if (!src.startsWith("codexpp-preview:")) return src;
  const existing = extensionPreviews.get(src);
  if (existing) return existing;
  const pending = request("preview", { src }).then(({ url }) => url);
  extensionPreviews.set(src, pending);
  if (extensionPreviews.size > 16) extensionPreviews.delete(extensionPreviews.keys().next().value);
  try {
    return await pending;
  } catch (error) {
    if (extensionPreviews.get(src) === pending) extensionPreviews.delete(src);
    throw error;
  }
}

// 两端只编辑草稿，发布时带回预检基线，交由后端复核。
function codexPlusValidPublishVersion(version) {
  const match = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/.exec(version);
  return !!match && !match[4]?.split(".").some(part => /^0\d+$/.test(part));
}

function codexPlusValidPublishRepoName(value) {
  const name = value.trim();
  return name !== "." && name !== ".." && /^[A-Za-z0-9_.-]+$/.test(name);
}

function codexPlusPublishVersion(version, part) {
  if (!codexPlusValidPublishVersion(version)) return "";
  const parts = version.split(/[-+]/, 1)[0].split(".");
  const index = ["major", "minor", "patch"].indexOf(part);
  parts[index] = String(BigInt(parts[index]) + 1n);
  return parts.fill("0", index + 1).join(".");
}

function codexPlusPublishPayload(report, { version, repoName, license }) {
  return {
    id: report.id, version: version.trim(), baseVersion: report.version,
    account: report.gh.account, publishedRepo: report.publishedRepo,
    repoName: report.publishedRepo ? report.suggestedRepoName : repoName.trim(),
    license: report.hasLicense ? "none" : license, generateReadme: true,
  };
}

const WEB_PLAZA_BASE_URL = "https://codexpp.cc/extensions.html";

function extensionWebPlazaUrl(repo) {
  return `${WEB_PLAZA_BASE_URL}?repo=${encodeURIComponent(repo.trim())}`;
}

function extensionDeepLinkUrl(repo, options) {
  const params = new URLSearchParams();
  if (repo.trim()) params.set("repo", repo.trim());
  if (options?.id) params.set("id", options.id);
  if (options?.channel) params.set("channel", options.channel);
  params.set("source", options?.source ?? "share");
  return `codexplusplus://v1/extension/install?${params.toString()}`;
}

function buildExtensionShareMarkdown({ name, repo, description, version }, english = false) {
  const install = extensionDeepLinkUrl(repo, { source: "markdown" });
  return [
    `### ${version ? `${name} v${version}` : name}`,
    description?.trim() && `\n> ${description.trim()}`,
    `- ${english ? "Marketplace: " : "拓展广场预览与介绍："}${extensionWebPlazaUrl(repo)}`,
    `- ${english ? "Install in Codex++: " : "Codex++ 一键安装："}\`${install}\``,
    `- ${english ? "GitHub: " : "源码仓库："}https://github.com/${repo}`,
  ].filter(Boolean).join("\n");
}
